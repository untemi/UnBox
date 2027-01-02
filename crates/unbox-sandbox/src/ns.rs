//! Built-in Linux namespace sandbox runner (zero `bwrap`).
//!
//! Runs inside `unbox internal-sandbox` as a dedicated short-lived launcher:
//! 1. Sets `PR_SET_PDEATHSIG(SIGKILL)` so the sandbox dies if the daemon dies.
//! 2. Unshares user, mount, PID, IPC, UTS, and (unless `--net`) network namespaces.
//! 3. Maps current UID/GID into the user namespace.
//! 4. Forks once so the child becomes PID 1 in the fresh PID namespace.
//! 5. Child builds a fresh tmpfs root, bind-mounts host system dirs read-only,
//!    hides host `$HOME` behind session scratch home, mounts `/proc`, `/dev`,
//!    `/tmp`, `/run/user/<uid>/wayland-0`, `/sandbox/{in,out}`, and declarative
//!    `--ro` / `--cow` (overlayfs) / `--rw` (+ write guards) mounts, then
//!    executes `pivot_root(".", ".")` + `umount2(".", MNT_DETACH)`.
//! 6. Child applies `RLIMIT`s, Landlock LSM, drops all capabilities, loads the
//!    cBPF seccomp filter, clears env, and `exec`s `/bin/sh -c <command>`.

use std::ffi::CString;
use std::fs;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use nix::sched::{CloneFlags, unshare};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{StatVfsMountFlags, statvfs};
use rustix::mount::{
    MountFlags, MountPropagationFlags, UnmountFlags, mount, mount_bind, mount_bind_recursive,
    mount_change, mount_remount, unmount,
};
use rustix::process::{Resource, Rlimit, Signal, getgid, getuid, setrlimit};
use rustix::system::sethostname;
use unbox_core::{Error, MountMode, MountSpec, Result};
use unbox_sys::ForkResult;

use crate::{LaunchSpec, WRITE_GUARDS, flatpak, landlock_policy, seccomp};

/// Top-level host directories skipped when mirroring `/` into the sandbox.
const SKIPPED_ROOT_ENTRIES: &[&str] = &[
    "proc",
    "dev",
    "tmp",
    "run",
    "mnt",
    "media",
    "root",
    "srv",
    "boot",
    "lost+found",
];

/// Execute the sandbox launcher inside `unbox internal-sandbox`.
/// Never returns on success for the child; returns the child exit code in parent.
pub fn run_internal(spec: LaunchSpec) -> Result<i32> {
    let ppid_before = unbox_sys::getppid();
    let _ = unbox_sys::set_pdeathsig(Signal::KILL.as_raw());
    if unbox_sys::getppid() != ppid_before {
        return Ok(128 + Signal::KILL.as_raw());
    }

    if !spec.policy.enabled {
        return exec_unsandboxed(&spec);
    }

    let uid = getuid().as_raw();
    let gid = getgid().as_raw();

    // Prepare CoW upper/work dirs and per-launch newroot mountpoint BEFORE
    // entering the mount namespace so cleanup can remove temporary dirs later.
    let pid = std::process::id();
    let newroot = spec.paths.work.join(format!("newroot-{pid}"));
    let launch_cow_base = spec.paths.cow.join(format!("launch-{pid}"));
    fs::create_dir_all(&newroot).map_err(|source| Error::Io {
        path: newroot.clone(),
        source,
    })?;
    fs::set_permissions(&newroot, fs::Permissions::from_mode(0o755)).ok();

    let mut cow_dirs: Vec<(PathBuf, PathBuf)> = Vec::new();
    for m in &spec.policy.mounts {
        if m.mode == MountMode::Cow {
            let base = spec.paths.cow.join(cow_dir_key(&m.source, &m.target));
            let upper = base.join("upper");
            let work = base.join("work");
            fs::create_dir_all(&upper).map_err(|source| Error::Io {
                path: upper.clone(),
                source,
            })?;
            fs::create_dir_all(&work).map_err(|source| Error::Io {
                path: work.clone(),
                source,
            })?;
            cow_dirs.push((upper, work));
        } else {
            cow_dirs.push((PathBuf::new(), PathBuf::new()));
        }
    }

    let mut flags = CloneFlags::CLONE_NEWUSER
        | CloneFlags::CLONE_NEWNS
        | CloneFlags::CLONE_NEWPID
        | CloneFlags::CLONE_NEWIPC
        | CloneFlags::CLONE_NEWUTS;
    if !spec.policy.net {
        flags |= CloneFlags::CLONE_NEWNET;
    }

    unshare(flags).map_err(|err| {
        let _ = fs::remove_dir(&newroot);
        Error::Sandbox(format!(
            "unshare namespaces failed (is unprivileged userns enabled?): {err}"
        ))
    })?;

    write_id_maps(uid, gid).inspect_err(|_| {
        let _ = fs::remove_dir(&newroot);
    })?;

    // Pipe used to detect parent death across the fork -> PR_SET_PDEATHSIG
    // window inside the new PID namespace (where getppid() is always 0).
    let (death_r, death_w) = unbox_sys::pipe_cloexec().map_err(|err| {
        let _ = fs::remove_dir(&newroot);
        Error::Sandbox(format!("create pdeathsig pipe failed: {err}"))
    })?;

    match unbox_sys::fork_single_threaded().map_err(|err| {
        let _ = fs::remove_dir(&newroot);
        let _ = fs::remove_dir_all(&launch_cow_base);
        Error::Sandbox(format!("fork into PID namespace failed: {err}"))
    })? {
        ForkResult::Parent(child_pid) => {
            drop(death_r);
            let status = unbox_sys::waitpid(child_pid)
                .map_err(|err| Error::Sandbox(format!("waitpid failed: {err}")))?;
            drop(death_w);
            let _ = fs::remove_dir(&newroot);
            let _ = fs::remove_dir_all(&launch_cow_base);
            Ok(unbox_sys::decode_wait_status(status))
        }
        ForkResult::Child => {
            drop(death_w);
            let _ = unbox_sys::set_pdeathsig(Signal::KILL.as_raw());
            let mut pfds = [PollFd::new(&death_r, PollFlags::IN)];
            let zero = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            if poll(&mut pfds, Some(&zero)).is_ok()
                && pfds[0]
                    .revents()
                    .intersects(PollFlags::HUP | PollFlags::ERR)
            {
                unbox_sys::exit_immediately(128 + Signal::KILL.as_raw());
            }
            drop(death_r);
            match run_pid1_child(&spec, &newroot, &cow_dirs, &launch_cow_base, uid, gid) {
                Ok(never) => match never {},
                Err(err) => {
                    eprintln!("unbox sandbox setup error: {err}");
                    unbox_sys::exit_immediately(126);
                }
            }
        }
    }
}

fn write_id_maps(uid: u32, gid: u32) -> Result<()> {
    fs::write("/proc/self/setgroups", b"deny\n").map_err(|source| {
        if source.kind() == std::io::ErrorKind::PermissionDenied {
            Error::Sandbox(format!(
                "writing /proc/self/setgroups denied ({source}); unprivileged user namespaces may be restricted by AppArmor (check kernel.apparmor_restrict_unprivileged_userns)"
            ))
        } else {
            Error::Io {
                path: PathBuf::from("/proc/self/setgroups"),
                source,
            }
        }
    })?;
    fs::write("/proc/self/uid_map", format!("{uid} {uid} 1\n")).map_err(|source| Error::Io {
        path: PathBuf::from("/proc/self/uid_map"),
        source,
    })?;
    fs::write("/proc/self/gid_map", format!("{gid} {gid} 1\n")).map_err(|source| Error::Io {
        path: PathBuf::from("/proc/self/gid_map"),
        source,
    })?;
    Ok(())
}

enum Never {}

fn run_pid1_child(
    spec: &LaunchSpec,
    newroot: &Path,
    cow_dirs: &[(PathBuf, PathBuf)],
    launch_cow_base: &Path,
    uid: u32,
    gid: u32,
) -> Result<Never> {
    // 1. Ensure mount propagation never leaks back to the host.
    mount_change(
        "/",
        MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
    )
    .map_err(|err| Error::Sandbox(format!("make root private failed: {err}")))?;

    // 2. Mount fresh tmpfs as the new rootfs.
    mount(
        "tmpfs",
        newroot,
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV,
        Some(c"mode=0755,size=64m"),
    )
    .map_err(|err| Error::Sandbox(format!("mount newroot tmpfs failed: {err}")))?;

    // Check if the command invokes an installed Flatpak application.
    let flatpak_launch = match flatpak::resolve_command_checked(&spec.command, &spec.policy.mounts)
    {
        flatpak::ResolveOutcome::NotFlatpak => None,
        flatpak::ResolveOutcome::Resolved(fp) => Some(*fp),
        flatpak::ResolveOutcome::Error(msg) => return Err(Error::Sandbox(msg)),
    };
    let mounted_flatpak = if let Some(ref fp) = flatpak_launch {
        Some(flatpak::mount_rootfs(
            newroot,
            fp,
            &spec.host_home,
            &spec.paths.tmp,
            uid,
            gid,
            spec.policy.net,
        )?)
    } else {
        // Determine which top-level dir contains $HOME (typically "home").
        let home_top = first_component(&spec.host_home);

        // 3. Mirror safe top-level host entries into newroot read-only.
        let entries = fs::read_dir("/").map_err(|source| Error::Io {
            path: PathBuf::from("/"),
            source,
        })?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if SKIPPED_ROOT_ENTRIES.contains(&name_str.as_ref()) {
                continue;
            }
            if home_top.as_deref() == Some(name_str.as_ref()) {
                continue;
            }
            let host_path = Path::new("/").join(&name);
            let dst = newroot.join(&name);
            let Ok(meta) = fs::symlink_metadata(&host_path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                if let Ok(target) = fs::read_link(&host_path) {
                    let _ = symlink(target, &dst);
                }
            } else if meta.is_dir() {
                fs::create_dir_all(&dst).map_err(|source| Error::Io {
                    path: dst.clone(),
                    source,
                })?;
                if mount_bind_recursive(&host_path, &dst).is_ok() {
                    if name_str == "sys" {
                        mask_sys_cgroups(&dst);
                        let _ = remount_ro_recursive(&dst);
                    } else if let Err(err) = remount_ro_recursive(&dst) {
                        let _ = unmount(&dst, UnmountFlags::DETACH);
                        return Err(err);
                    }
                }
            }
        }

        // Mask canonical $HOME (and its canonical parent, e.g. /var/home on
        // OSTree/Silverblue hosts where /home -> var/home) if mirroring top-level
        // directories exposed it inside newroot.
        mask_canonical_home(newroot, &spec.host_home, home_top.as_deref())?;

        // Hide sensitive /var subpaths if /var was mirrored.
        for hidden_var in ["var/log", "var/tmp", "var/backups"] {
            let p = newroot.join(hidden_var);
            if p.is_dir() {
                let _ = mount(
                    "tmpfs",
                    &p,
                    "tmpfs",
                    MountFlags::NOSUID | MountFlags::NODEV | MountFlags::RDONLY,
                    Some(c"mode=0755,size=1m"),
                );
            }
        }

        // Mask session base if it lives outside /tmp and /run.
        if !spec.paths.base.starts_with("/tmp")
            && !spec.paths.base.starts_with("/run")
            && let Ok(rel) = spec.paths.base.strip_prefix("/")
        {
            let p = newroot.join(rel);
            if p.exists() {
                let _ = mount(
                    "tmpfs",
                    &p,
                    "tmpfs",
                    MountFlags::NOSUID | MountFlags::NODEV | MountFlags::RDONLY,
                    Some(c"mode=0700,size=1m"),
                );
            }
        }
        None
    };

    // 4. Mount session scratch $HOME (hiding real host $HOME completely).
    let rel_home = spec
        .host_home
        .strip_prefix("/")
        .map_err(|_| Error::Sandbox("host_home must be absolute".into()))?;
    let sandbox_home = newroot.join(rel_home);
    fs::create_dir_all(&sandbox_home).map_err(|source| Error::Io {
        path: sandbox_home.clone(),
        source,
    })?;
    mount_bind(&spec.paths.home, &sandbox_home)
        .map_err(|err| Error::Sandbox(format!("bind scratch HOME failed: {err}")))?;

    // 5. Mount session private /tmp (plus optional isolated Xwayland socket).
    let sandbox_tmp = newroot.join("tmp");
    fs::create_dir_all(&sandbox_tmp).map_err(|source| Error::Io {
        path: sandbox_tmp.clone(),
        source,
    })?;
    fs::set_permissions(&sandbox_tmp, fs::Permissions::from_mode(0o1777)).ok();
    mount_bind(&spec.paths.tmp, &sandbox_tmp)
        .map_err(|err| Error::Sandbox(format!("bind scratch /tmp failed: {err}")))?;

    if let (Some(display_num), Some(host_x11_sock)) = (spec.x11_display, spec.x11_socket.as_deref())
        && host_x11_sock.exists()
    {
        // Mount a fresh private tmpfs on /tmp/.X11-unix without following any
        // symlink a prior or concurrent exec may plant inside persistent spec.paths.tmp.
        let x11_rel_dir = Path::new("tmp/.X11-unix");
        let x11_dir_fd =
            unbox_sys::ensure_dir_no_follow(newroot, x11_rel_dir, true).map_err(|source| {
                Error::Io {
                    path: newroot.join(x11_rel_dir),
                    source,
                }
            })?;
        let x11_dir_proc = PathBuf::from(format!("/proc/self/fd/{}", x11_dir_fd.as_raw_fd()));
        mount(
            "tmpfs",
            &x11_dir_proc,
            "tmpfs",
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
            Some(c"mode=1777,size=1m"),
        )
        .map_err(|err| Error::Sandbox(format!("mount /tmp/.X11-unix tmpfs failed: {err}")))?;
        drop(x11_dir_fd);

        let sock_rel = PathBuf::from(format!("tmp/.X11-unix/X{display_num}"));
        let x11_file_fd =
            unbox_sys::ensure_file_no_follow(newroot, &sock_rel).map_err(|source| Error::Io {
                path: newroot.join(&sock_rel),
                source,
            })?;
        let x11_file_proc = PathBuf::from(format!("/proc/self/fd/{}", x11_file_fd.as_raw_fd()));
        mount_bind(host_x11_sock, &x11_file_proc)
            .map_err(|err| Error::Sandbox(format!("bind xwayland socket failed: {err}")))?;
    }

    // 6. Mount fresh /run with single-file bind of the host compositor Wayland socket.
    let sandbox_run = newroot.join("run");
    fs::create_dir_all(&sandbox_run).map_err(|source| Error::Io {
        path: sandbox_run.clone(),
        source,
    })?;
    mount(
        "tmpfs",
        &sandbox_run,
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV,
        Some(c"mode=0755,size=16m"),
    )
    .map_err(|err| Error::Sandbox(format!("mount /run tmpfs failed: {err}")))?;

    let xdg_run = sandbox_run.join(format!("user/{uid}"));
    fs::create_dir_all(&xdg_run).map_err(|source| Error::Io {
        path: xdg_run.clone(),
        source,
    })?;
    fs::set_permissions(&xdg_run, fs::Permissions::from_mode(0o700)).ok();

    if spec.paths.wayland_sock.exists() {
        let wl_fd = unbox_sys::ensure_file_no_follow(&xdg_run, Path::new("wayland-0")).map_err(
            |source| Error::Io {
                path: xdg_run.join("wayland-0"),
                source,
            },
        )?;
        let wl_proc = PathBuf::from(format!("/proc/self/fd/{}", wl_fd.as_raw_fd()));
        mount_bind(&spec.paths.wayland_sock, &wl_proc)
            .map_err(|err| Error::Sandbox(format!("bind wayland socket failed: {err}")))?;
    }
    if flatpak_launch.is_some() {
        flatpak::mount_host_assets(&sandbox_run);
    }

    // 7. Mount /sandbox/in (RO) and /sandbox/out (RW) staging dirs.
    let sandbox_in = newroot.join("sandbox/in");
    let sandbox_out = newroot.join("sandbox/out");
    fs::create_dir_all(&sandbox_in).map_err(|source| Error::Io {
        path: sandbox_in.clone(),
        source,
    })?;
    fs::create_dir_all(&sandbox_out).map_err(|source| Error::Io {
        path: sandbox_out.clone(),
        source,
    })?;
    mount_bind(&spec.paths.input, &sandbox_in)
        .map_err(|err| Error::Sandbox(format!("bind /sandbox/in failed: {err}")))?;
    remount_ro(&sandbox_in)?;
    mount_bind(&spec.paths.out, &sandbox_out)
        .map_err(|err| Error::Sandbox(format!("bind /sandbox/out failed: {err}")))?;

    // 8. Mount minimal private /dev (plus /dev/pts, /dev/shm, and optional /dev/dri).
    setup_dev(newroot, spec.policy.gpu)?;

    // 9. Mount fresh /proc for the new PID namespace.
    let sandbox_proc = newroot.join("proc");
    fs::create_dir_all(&sandbox_proc).map_err(|source| Error::Io {
        path: sandbox_proc.clone(),
        source,
    })?;
    mount(
        "proc",
        &sandbox_proc,
        "proc",
        MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        None,
    )
    .map_err(|err| Error::Sandbox(format!("mount /proc failed: {err}")))?;

    // 10. Apply user-declared mounts (--ro, --cow, --rw + write guards) shallowest-first.
    let mut rw_roots: Vec<PathBuf> = Vec::new();
    for p in [&spec.paths.home, &spec.paths.tmp, &spec.paths.out] {
        if let Ok(canon) = fs::canonicalize(p) {
            rw_roots.push(canon);
        }
    }
    for m in &spec.policy.mounts {
        if m.mode == MountMode::Rw
            && let Ok(canon) = fs::canonicalize(&m.source)
        {
            rw_roots.push(canon);
        }
    }

    let mut indexed: Vec<(usize, &MountSpec)> = spec.policy.mounts.iter().enumerate().collect();
    indexed.sort_by_key(|(_, m)| m.target.components().count());
    for (idx, m) in indexed {
        apply_user_mount(newroot, m, &cow_dirs[idx], launch_cow_base, &rw_roots)?;
    }

    // 11. Pivot into the new root and detach the old host root completely!
    std::env::set_current_dir(newroot).map_err(|source| Error::Io {
        path: newroot.to_path_buf(),
        source,
    })?;
    unbox_sys::pivot_root(c".", c".")
        .map_err(|err| Error::Sandbox(format!("pivot_root failed: {err}")))?;
    unmount(".", UnmountFlags::DETACH)
        .map_err(|err| Error::Sandbox(format!("detach old root failed: {err}")))?;
    std::env::set_current_dir("/").map_err(|source| Error::Io {
        path: PathBuf::from("/"),
        source,
    })?;

    // 12. Set hostname inside UTS namespace.
    let _ = sethostname(b"unbox");

    // 13. Apply resource limits (anti-fork-bomb, no core dumps).
    setrlimit(
        Resource::Core,
        Rlimit {
            current: Some(0),
            maximum: Some(0),
        },
    )
    .map_err(|err| Error::Sandbox(format!("setrlimit RLIMIT_CORE failed: {err}")))?;
    if spec.policy.max_procs > 0
        && let Err(err) = setrlimit(
            Resource::Nproc,
            Rlimit {
                current: Some(spec.policy.max_procs),
                maximum: Some(spec.policy.max_procs),
            },
        )
        && err != rustix::io::Errno::PERM
    {
        return Err(Error::Sandbox(format!(
            "setrlimit RLIMIT_NPROC failed: {err}"
        )));
    }

    // 14. Apply Landlock LSM filesystem allowlist.
    let (extra_ro, extra_rw) = if flatpak_launch.is_some() {
        (flatpak::extra_ro_paths(), flatpak::extra_rw_paths())
    } else {
        (Vec::new(), Vec::new())
    };
    let _ = landlock_policy::apply(&spec.host_home, &spec.policy.mounts, &extra_ro, &extra_rw)?;

    // 15. Drop all capabilities.
    unbox_sys::drop_all_caps()
        .map_err(|err| Error::Sandbox(format!("drop capabilities failed: {err}")))?;

    // 16. Load cBPF seccomp filter (also sets PR_SET_NO_NEW_PRIVS).
    seccomp::apply(spec.policy.allow_32bit)?;

    // 17. Chdir into requested working directory (or scratch $HOME).
    let cwd = flatpak_launch
        .as_ref()
        .and_then(|fp| fp.cwd_override.as_deref())
        .or(spec.cwd.as_deref())
        .map(PathBuf::from)
        .unwrap_or_else(|| spec.host_home.clone());
    if std::env::set_current_dir(&cwd).is_err() {
        let _ = std::env::set_current_dir(&spec.host_home);
    }

    // 18. Exec user command with clean environment.
    let mut cmd = Command::new("/bin/sh");
    if let (Some(fp), Some(mounted)) = (&flatpak_launch, &mounted_flatpak) {
        cmd.arg("-c").arg(&fp.inner_command);
        apply_clean_env(&mut cmd, spec, uid, false);
        flatpak::apply_env(&mut cmd, fp, mounted, &spec.host_home, spec.policy.gpu);
    } else {
        cmd.arg("-c").arg(&spec.command);
        apply_clean_env(&mut cmd, spec, uid, false);
    }
    let err = cmd.exec();
    Err(Error::Sandbox(format!("exec /bin/sh failed: {err}")))
}

fn setup_dev(newroot: &Path, gpu: bool) -> Result<()> {
    let dev = newroot.join("dev");
    fs::create_dir_all(&dev).map_err(|source| Error::Io {
        path: dev.clone(),
        source,
    })?;
    mount(
        "tmpfs",
        &dev,
        "tmpfs",
        MountFlags::NOSUID,
        Some(c"mode=0755,size=16m"),
    )
    .map_err(|err| Error::Sandbox(format!("mount /dev tmpfs failed: {err}")))?;

    for node in ["null", "zero", "full", "random", "urandom", "tty"] {
        let src = Path::new("/dev").join(node);
        if src.exists() {
            let dst_fd =
                unbox_sys::ensure_file_no_follow(&dev, Path::new(node)).map_err(|source| {
                    Error::Io {
                        path: dev.join(node),
                        source,
                    }
                })?;
            let dst_proc = PathBuf::from(format!("/proc/self/fd/{}", dst_fd.as_raw_fd()));
            mount_bind(&src, &dst_proc)
                .map_err(|err| Error::Sandbox(format!("bind /dev/{node} failed: {err}")))?;
        }
    }

    let _ = symlink("/proc/self/fd", dev.join("fd"));
    let _ = symlink("/proc/self/fd/0", dev.join("stdin"));
    let _ = symlink("/proc/self/fd/1", dev.join("stdout"));
    let _ = symlink("/proc/self/fd/2", dev.join("stderr"));

    // /dev/shm for Wayland wl_shm and apps
    let shm = dev.join("shm");
    fs::create_dir_all(&shm).map_err(|source| Error::Io {
        path: shm.clone(),
        source,
    })?;
    mount(
        "tmpfs",
        &shm,
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV,
        Some(c"mode=1777,size=256m"),
    )
    .map_err(|err| Error::Sandbox(format!("mount /dev/shm failed: {err}")))?;

    // /dev/pts for terminal emulators
    let pts = dev.join("pts");
    fs::create_dir_all(&pts).map_err(|source| Error::Io {
        path: pts.clone(),
        source,
    })?;
    if mount(
        "devpts",
        &pts,
        "devpts",
        MountFlags::NOSUID | MountFlags::NOEXEC,
        Some(c"newinstance,ptmxmode=0666,mode=0620"),
    )
    .is_ok()
    {
        let _ = symlink("pts/ptmx", dev.join("ptmx"));
    }

    if gpu && Path::new("/dev/dri").is_dir() {
        let dri = dev.join("dri");
        fs::create_dir_all(&dri).map_err(|source| Error::Io {
            path: dri.clone(),
            source,
        })?;
        let _ = mount_bind_recursive("/dev/dri", &dri);
    }

    Ok(())
}

/// Deterministic hash key for a `--cow` mount's `upper`/`work` directories,
/// keyed by `(source, target)` so replacing a mount at the same target with a
/// different source never reuses stale overlayfs files or whiteouts.
fn cow_dir_key(source: &Path, target: &Path) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in source
        .as_os_str()
        .as_bytes()
        .iter()
        .chain(std::iter::once(&0u8))
        .chain(target.as_os_str().as_bytes().iter())
    {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3);
        h2 ^= u64::from(b);
    }
    format!("m-{h1:016x}{h2:016x}")
}

/// Mask `/sys/fs/cgroup` with an empty read-only tmpfs so user-delegated
/// systemd cgroup slices are never writable from inside the sandbox.
pub(crate) fn mask_sys_cgroups(sys_dir: &Path) {
    let cgroup = sys_dir.join("fs/cgroup");
    if cgroup.is_dir() {
        let _ = mount(
            "tmpfs",
            &cgroup,
            "tmpfs",
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC | MountFlags::RDONLY,
            Some(c"mode=0555,size=1m"),
        );
    }
}

/// Mask canonical `$HOME` (and its canonical parent, e.g. `/var/home` on
/// OSTree/Silverblue systems where `/home -> var/home`) if it became visible
/// inside `newroot` via a mirrored top-level host directory.
fn mask_canonical_home(newroot: &Path, host_home: &Path, home_top: Option<&str>) -> Result<()> {
    if let Some(parent) = host_home.parent()
        && parent != Path::new("/")
        && let Ok(canon_parent) = fs::canonicalize(parent)
        && canon_parent != Path::new("/")
        && first_component(&canon_parent).as_deref() != home_top
        && let Ok(rel_parent) = canon_parent.strip_prefix("/")
    {
        let p = newroot.join(rel_parent);
        if p.exists() {
            mount(
                "tmpfs",
                &p,
                "tmpfs",
                MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC | MountFlags::RDONLY,
                Some(c"mode=0755,size=1m"),
            )
            .map_err(|err| {
                Error::Sandbox(format!(
                    "mask canonical home parent {} failed: {err}",
                    canon_parent.display()
                ))
            })?;
            return Ok(());
        }
    }

    if let Ok(canon_home) = fs::canonicalize(host_home)
        && canon_home != host_home
        && let Ok(rel_home) = canon_home.strip_prefix("/")
    {
        let p = newroot.join(rel_home);
        if p.exists() {
            mount(
                "tmpfs",
                &p,
                "tmpfs",
                MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC | MountFlags::RDONLY,
                Some(c"mode=0700,size=1m"),
            )
            .map_err(|err| {
                Error::Sandbox(format!(
                    "mask canonical home {} failed: {err}",
                    canon_home.display()
                ))
            })?;
        }
    }
    Ok(())
}

/// Reject any mount whose `spec.source` is itself a symlink or traverses a
/// symlink beneath an existing writable `--rw` mount or session scratch dir.
fn validate_source_no_symlink_escape(raw_source: &Path, rw_roots: &[PathBuf]) -> Result<()> {
    let lmeta = fs::symlink_metadata(raw_source).map_err(|source| Error::Io {
        path: raw_source.to_path_buf(),
        source,
    })?;
    if lmeta.file_type().is_symlink() {
        return Err(Error::Sandbox(format!(
            "refusing to mount symlink source '{}'",
            raw_source.display()
        )));
    }

    // Walk ancestors of `raw_source`; if an ancestor matches (or canonicalizes to)
    // a writable root, verify every deeper component in `raw_source` is not a symlink.
    let mut prefix = PathBuf::new();
    let mut inside_rw = false;
    for comp in raw_source.components() {
        prefix.push(comp);
        if inside_rw {
            if let Ok(meta) = fs::symlink_metadata(&prefix)
                && meta.file_type().is_symlink()
            {
                return Err(Error::Sandbox(format!(
                    "refusing to follow symlink '{}' inside writable mount",
                    prefix.display()
                )));
            }
        } else if let Ok(canon_prefix) = fs::canonicalize(&prefix)
            && rw_roots.iter().any(|rw| rw == &canon_prefix)
        {
            inside_rw = true;
        }
    }
    Ok(())
}

fn apply_user_mount(
    newroot: &Path,
    spec: &MountSpec,
    cow_pair: &(PathBuf, PathBuf),
    launch_cow_base: &Path,
    rw_roots: &[PathBuf],
) -> Result<()> {
    validate_source_no_symlink_escape(&spec.source, rw_roots)?;

    // Open `spec.source` directly without following any symlinks (`session.rs`
    // and `access.rs` already canonicalize `spec.source`), eliminating any
    // TOCTOU window between symlink validation and bind-mounting.
    let source = &spec.source;
    let source_fd = unbox_sys::open_path_no_follow(source).map_err(|err| {
        Error::Sandbox(format!(
            "open mount source {} without symlinks failed: {err}",
            source.display()
        ))
    })?;
    let source_proc = PathBuf::from(format!("/proc/self/fd/{}", source_fd.as_raw_fd()));

    let rel = spec
        .target
        .strip_prefix("/")
        .map_err(|_| Error::InvalidArgument("mount target must be absolute".into()))?;
    let dst = newroot.join(rel);

    let is_dir = fs::metadata(&source_proc)
        .map_err(|err| Error::Io {
            path: source.clone(),
            source: err,
        })?
        .is_dir();
    let dst_fd = if is_dir {
        unbox_sys::ensure_dir_no_follow(newroot, rel, false)
    } else {
        unbox_sys::ensure_file_no_follow(newroot, rel)
    }
    .map_err(|err| {
        Error::Sandbox(format!(
            "prepare mount target {} inside newroot failed (symlink?): {err}",
            spec.target.display()
        ))
    })?;
    let dst_proc = PathBuf::from(format!("/proc/self/fd/{}", dst_fd.as_raw_fd()));

    match spec.mode {
        MountMode::Ro => {
            mount_bind(&source_proc, &dst_proc).map_err(|err| {
                Error::Sandbox(format!("ro bind {} failed: {err}", source.display()))
            })?;
            drop(dst_fd);
            let mounted_fd = unbox_sys::open_under_no_follow(newroot, rel).map_err(|err| {
                Error::Sandbox(format!(
                    "reopen ro mount {} failed: {err}",
                    spec.target.display()
                ))
            })?;
            remount_ro_fd(mounted_fd.as_raw_fd(), &spec.target, false)?;
        }
        MountMode::Cow => {
            if !is_dir {
                return Err(Error::InvalidArgument(format!(
                    "cow overlay mount requires a directory: {}",
                    source.display()
                )));
            }
            mount_cow_overlay(
                source,
                &dst_proc,
                cow_pair,
                &launch_cow_base.join(cow_dir_key(&spec.source, &spec.target)),
            )?;
        }
        MountMode::Rw => {
            mount_bind(&source_proc, &dst_proc).map_err(|err| {
                Error::Sandbox(format!("rw bind {} failed: {err}", source.display()))
            })?;
            drop(dst_fd);
            if spec.guards && is_dir {
                for guard_rel in WRITE_GUARDS {
                    // Open guard source strictly beneath `source` without following symlinks.
                    let Ok(g_src_fd) =
                        unbox_sys::open_under_no_follow(source, Path::new(guard_rel))
                    else {
                        continue;
                    };
                    let g_src_proc =
                        PathBuf::from(format!("/proc/self/fd/{}", g_src_fd.as_raw_fd()));
                    let g_rel = rel.join(guard_rel);
                    let Ok(g_dst_fd) = unbox_sys::open_under_no_follow(newroot, &g_rel) else {
                        continue;
                    };
                    let g_dst_proc =
                        PathBuf::from(format!("/proc/self/fd/{}", g_dst_fd.as_raw_fd()));
                    mount_bind(&g_src_proc, &g_dst_proc).map_err(|err| {
                        Error::Sandbox(format!(
                            "bind write guard {} failed: {err}",
                            dst.join(guard_rel).display()
                        ))
                    })?;
                    drop(g_dst_fd);
                    let g_mounted_fd =
                        unbox_sys::open_under_no_follow(newroot, &g_rel).map_err(|err| {
                            Error::Sandbox(format!(
                                "reopen write guard {} failed: {err}",
                                dst.join(guard_rel).display()
                            ))
                        })?;
                    remount_ro_fd(g_mounted_fd.as_raw_fd(), &spec.target.join(guard_rel), true)?;
                }
            }
        }
    }
    Ok(())
}

/// Mount a `--cow` overlayfs directory.
///
/// Tries the session's shared `upper`/`work` directories first so sequential
/// `exec` calls share copy-on-write state. If another concurrent process in the
/// same session currently holds an overlayfs mount on those directories
/// (`EBUSY` from Linux's `ovl_inuse_trylock`), transparently falls back to a
/// per-launch `upper`/`work` pair under `fallback_base`, stacking the session's
/// shared upper layer read-only over `source` (or directly over `source` if the
/// kernel rejects an in-use lower layer). Host files are never written.
fn mount_cow_overlay(
    source: &Path,
    dst: &Path,
    shared_pair: &(PathBuf, PathBuf),
    fallback_base: &Path,
) -> Result<()> {
    let (shared_upper, shared_work) = shared_pair;
    let src_lower = escape_overlay_lowerdir(source);
    let shared_upper_dir = escape_overlay_dir(shared_upper);
    let shared_upper_lower = escape_overlay_lowerdir(shared_upper);
    let shared_work_dir = escape_overlay_dir(shared_work);

    let mut primary_opts = Vec::new();
    primary_opts.extend_from_slice(b"lowerdir=");
    primary_opts.extend_from_slice(&src_lower);
    primary_opts.extend_from_slice(b",upperdir=");
    primary_opts.extend_from_slice(&shared_upper_dir);
    primary_opts.extend_from_slice(b",workdir=");
    primary_opts.extend_from_slice(&shared_work_dir);
    primary_opts.extend_from_slice(b",userxattr");

    match try_mount_overlay(dst, &primary_opts)? {
        Ok(()) => return Ok(()),
        Err(rustix::io::Errno::BUSY) => {}
        Err(err) => {
            return Err(Error::Sandbox(format!(
                "cow overlay mount {} failed: {err}",
                source.display()
            )));
        }
    }

    // Another active process in this session holds the shared upper/work pair.
    // Provision an isolated per-launch upper/work pair so concurrent execs
    // never fail with EBUSY while keeping the host directory strictly untouched.
    let launch_upper = fallback_base.join("upper");
    let launch_work = fallback_base.join("work");
    fs::create_dir_all(&launch_upper).map_err(|source_err| Error::Io {
        path: launch_upper.clone(),
        source: source_err,
    })?;
    fs::create_dir_all(&launch_work).map_err(|source_err| Error::Io {
        path: launch_work.clone(),
        source: source_err,
    })?;
    let launch_upper_dir = escape_overlay_dir(&launch_upper);
    let launch_work_dir = escape_overlay_dir(&launch_work);

    // First try stacking the session's shared upperdir read-only over the host
    // lowerdir so prior CoW edits in the session remain visible to concurrent
    // launches.
    let mut stacked_opts = Vec::new();
    stacked_opts.extend_from_slice(b"lowerdir=");
    stacked_opts.extend_from_slice(&shared_upper_lower);
    stacked_opts.push(b':');
    stacked_opts.extend_from_slice(&src_lower);
    stacked_opts.extend_from_slice(b",upperdir=");
    stacked_opts.extend_from_slice(&launch_upper_dir);
    stacked_opts.extend_from_slice(b",workdir=");
    stacked_opts.extend_from_slice(&launch_work_dir);
    stacked_opts.extend_from_slice(b",userxattr");

    if try_mount_overlay(dst, &stacked_opts)?.is_ok() {
        return Ok(());
    }

    // Some kernel configurations reject an in-use upperdir as a lowerdir; fall
    // back to mounting directly over the host source with the fresh per-launch
    // upper/work directories.
    let _ = fs::remove_dir_all(&launch_work);
    fs::create_dir_all(&launch_work).map_err(|source_err| Error::Io {
        path: launch_work.clone(),
        source: source_err,
    })?;
    let mut direct_opts = Vec::new();
    direct_opts.extend_from_slice(b"lowerdir=");
    direct_opts.extend_from_slice(&src_lower);
    direct_opts.extend_from_slice(b",upperdir=");
    direct_opts.extend_from_slice(&launch_upper_dir);
    direct_opts.extend_from_slice(b",workdir=");
    direct_opts.extend_from_slice(&launch_work_dir);
    direct_opts.extend_from_slice(b",userxattr");

    try_mount_overlay(dst, &direct_opts)?.map_err(|err| {
        Error::Sandbox(format!(
            "cow overlay mount {} failed: {err}",
            source.display()
        ))
    })
}

fn try_mount_overlay(
    dst: &Path,
    opts: &[u8],
) -> Result<std::result::Result<(), rustix::io::Errno>> {
    let opts_c =
        CString::new(opts).map_err(|_| Error::InvalidArgument("mount path contains NUL".into()))?;
    Ok(mount(
        "overlay",
        dst,
        "overlay",
        MountFlags::NOSUID | MountFlags::NODEV,
        Some(opts_c.as_c_str()),
    ))
}

/// Escape `lowerdir` path bytes for Linux overlayfs (`\`, `,`, and `:` are
/// special in `lowerdir`).
fn escape_overlay_lowerdir(path: &Path) -> Vec<u8> {
    let raw = path.as_os_str().as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    for &b in raw {
        if matches!(b, b'\\' | b',' | b':') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out
}

/// Escape `upperdir`/`workdir` path bytes for Linux overlayfs (only `\` and `,`
/// are unescaped by `ovl_parse_opt`; escaping `:` causes `ENOENT`).
fn escape_overlay_dir(path: &Path) -> Vec<u8> {
    let raw = path.as_os_str().as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    for &b in raw {
        if matches!(b, b'\\' | b',') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out
}

/// Remount a bind mount read-only, preferring `mount_setattr(2)` (which adds
/// `MOUNT_ATTR_RDONLY | NOSUID | NODEV` without clearing locked flags) and
/// falling back to `mount(MS_REMOUNT | MS_BIND | MS_RDONLY)`.
pub(crate) fn remount_ro(path: &Path) -> Result<()> {
    if let Ok(c_path) = CString::new(path.as_os_str().as_bytes())
        && unbox_sys::mount_setattr_ro(&c_path, false).is_ok()
    {
        return Ok(());
    }
    remount_ro_legacy(path)
}

/// Remount an already-opened mount fd read-only (optionally recursively).
pub(crate) fn remount_ro_fd(fd: RawFd, label: &Path, recursive: bool) -> Result<()> {
    if unbox_sys::mount_setattr_ro_fd(fd, recursive).is_ok() {
        return Ok(());
    }
    let proc_fd = PathBuf::from(format!("/proc/self/fd/{fd}"));
    remount_ro_legacy(&proc_fd)
        .map_err(|err| Error::Sandbox(format!("remount_ro {} failed: {err}", label.display())))
}

/// Remount a bind mount and all nested submounts read-only, preferring atomic
/// `mount_setattr(AT_RECURSIVE)` with a `/proc/self/mountinfo` fallback.
pub(crate) fn remount_ro_recursive(path: &Path) -> Result<()> {
    if let Ok(c_path) = CString::new(path.as_os_str().as_bytes())
        && unbox_sys::mount_setattr_ro(&c_path, true).is_ok()
    {
        return Ok(());
    }
    // Fallback for kernels older than 5.12: remount `path` and every submount
    // listed beneath `path` in `/proc/self/mountinfo`.
    remount_ro_legacy(path)?;
    if let Ok(info) = fs::read_to_string("/proc/self/mountinfo") {
        let mut submounts: Vec<PathBuf> = info
            .lines()
            .filter_map(parse_mountinfo_target)
            .filter(|mp| mp != path && mp.starts_with(path))
            .collect();
        submounts.sort();
        submounts.dedup();
        for sub in submounts {
            remount_ro_legacy(&sub)?;
        }
    }
    Ok(())
}

fn parse_mountinfo_target(line: &str) -> Option<PathBuf> {
    let raw = line.split_whitespace().nth(4)?;
    // Unescape octal sequences (\040, \011, \012, \134) from procfs mountinfo.
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&out)))
}

fn remount_ro_legacy(path: &Path) -> Result<()> {
    let mut flags = MountFlags::BIND | MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV;
    if let Ok(vfs) = statvfs(path) {
        let f = vfs.f_flag;
        if f.contains(StatVfsMountFlags::NOEXEC) {
            flags |= MountFlags::NOEXEC;
        }
        if f.contains(StatVfsMountFlags::NOATIME) {
            flags |= MountFlags::NOATIME;
        }
        if f.contains(StatVfsMountFlags::NODIRATIME) {
            flags |= MountFlags::NODIRATIME;
        }
        if f.contains(StatVfsMountFlags::RELATIME) {
            flags |= MountFlags::RELATIME;
        }
    }
    mount_remount(path, flags, c"")
        .map_err(|err| Error::Sandbox(format!("remount_ro {} failed: {err}", path.display())))
}

fn first_component(path: &Path) -> Option<String> {
    for c in path.components() {
        if let Component::Normal(s) = c {
            return Some(s.to_string_lossy().into_owned());
        }
    }
    None
}

/// Force software rendering environment variables when GPU access is disabled.
pub(crate) fn apply_software_renderer_env(cmd: &mut Command) {
    cmd.env("GSK_RENDERER", "cairo")
        .env("LIBGL_ALWAYS_SOFTWARE", "1");
}

fn apply_clean_env(cmd: &mut Command, spec: &LaunchSpec, uid: u32, unsandboxed: bool) {
    cmd.env_clear();
    let home = if unsandboxed {
        spec.paths.home.display().to_string()
    } else {
        spec.host_home.display().to_string()
    };
    let xdg_runtime = if unsandboxed {
        spec.paths.work.display().to_string()
    } else {
        format!("/run/user/{uid}")
    };
    let wayland_display = if unsandboxed {
        spec.paths
            .wayland_sock
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "wayland-0".into())
    } else {
        "wayland-0".into()
    };

    let path_env = if Path::new("/var/lib/flatpak/exports/bin").is_dir() {
        "/usr/local/bin:/usr/bin:/bin:/var/lib/flatpak/exports/bin"
    } else {
        "/usr/local/bin:/usr/bin:/bin"
    };

    cmd.env("HOME", home)
        .env(
            "USER",
            std::env::var("USER").unwrap_or_else(|_| "user".into()),
        )
        .env("PATH", path_env)
        .env("SHELL", "/bin/sh")
        .env("TERM", "xterm-256color")
        .env(
            "LANG",
            std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".into()),
        )
        .env("XDG_RUNTIME_DIR", xdg_runtime)
        .env("WAYLAND_DISPLAY", wayland_display)
        .env("XDG_SESSION_TYPE", "wayland")
        .env("XDG_CURRENT_DESKTOP", "UnBox")
        .env("XDG_DATA_DIRS", "/usr/local/share:/usr/share")
        .env("XDG_CONFIG_DIRS", "/etc/xdg")
        .env("SDL_AUDIODRIVER", "dummy")
        .env("PULSE_SERVER", "unix:/dev/null")
        .env("NO_AT_BRIDGE", "1");

    if let Some(display_num) = spec.x11_display {
        cmd.env("DISPLAY", format!(":{display_num}"))
            .env("GDK_BACKEND", "wayland,x11")
            .env("QT_QPA_PLATFORM", "wayland;xcb")
            .env("QT_X11_NO_MITSHM", "1");
    } else {
        cmd.env("GDK_BACKEND", "wayland")
            .env("QT_QPA_PLATFORM", "wayland");
    }

    if !spec.policy.gpu {
        apply_software_renderer_env(cmd);
    }
}

fn exec_unsandboxed(spec: &LaunchSpec) -> Result<i32> {
    let uid = getuid().as_raw();
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(&spec.command);
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    } else {
        cmd.current_dir(&spec.paths.home);
    }
    apply_clean_env(&mut cmd, spec, uid, true);
    let err = cmd.exec();
    Err(Error::Sandbox(format!("exec failed: {err}")))
}

/// Resolve the running executable path, stripping Linux's `" (deleted)"` suffix
/// when a long-lived `unbox mcp` process spawns helpers after `cargo install --force`.
pub fn current_exe_path() -> std::io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    if let Some(s) = exe.to_str()
        && let Some(stripped) = s.strip_suffix(" (deleted)")
    {
        let candidate = std::path::PathBuf::from(stripped);
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    Ok(exe)
}

/// Probe whether unprivileged user namespaces work on this host (for `unbox doctor`).
pub fn probe_userns() -> bool {
    let Ok(exe) = current_exe_path() else {
        return false;
    };
    Command::new(exe)
        .arg("internal-probe-userns")
        .status()
        .is_ok_and(|s| s.success())
}

/// Child entry point for `unbox internal-probe-userns`.
pub fn run_userns_probe() -> bool {
    let uid = getuid().as_raw();
    let gid = getgid().as_raw();
    unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS).is_ok()
        && write_id_maps(uid, gid).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_overlay_opt_escapes_delimiters() {
        assert_eq!(
            escape_overlay_lowerdir(Path::new("/tmp/a,b:c\\d")),
            b"/tmp/a\\,b\\:c\\\\d"
        );
        assert_eq!(
            escape_overlay_dir(Path::new("/tmp/a,b:c\\d")),
            b"/tmp/a\\,b:c\\\\d"
        );
        assert_eq!(
            escape_overlay_lowerdir(Path::new("/tmp/simple/path")),
            b"/tmp/simple/path"
        );
    }

    #[test]
    fn cow_dir_key_distinguishes_sources_at_same_target() {
        let k1 = cow_dir_key(Path::new("/tmp/dir-a"), Path::new("/work"));
        let k2 = cow_dir_key(Path::new("/tmp/dir-b"), Path::new("/work"));
        let k1_again = cow_dir_key(Path::new("/tmp/dir-a"), Path::new("/work"));
        assert_eq!(k1, k1_again);
        assert_ne!(k1, k2);
    }

    #[test]
    fn validate_source_rejects_symlinks_and_rw_subtree_symlinks() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("unbox-ns-src-test-{}-{nanos}", std::process::id()));
        let rw = root.join("rw");
        let real_sub = rw.join("real");
        let secret = root.join("secret");
        fs::create_dir_all(&real_sub).unwrap();
        fs::create_dir_all(&secret).unwrap();
        let link = rw.join("link");
        symlink(&secret, &link).unwrap();
        let nested_in_secret = secret.join("file.txt");
        fs::write(&nested_in_secret, b"top-secret").unwrap();

        let rw_canon = fs::canonicalize(&rw).unwrap();
        assert!(
            validate_source_no_symlink_escape(&real_sub, std::slice::from_ref(&rw_canon)).is_ok()
        );
        assert!(validate_source_no_symlink_escape(&link, std::slice::from_ref(&rw_canon)).is_err());
        assert!(
            validate_source_no_symlink_escape(
                &link.join("file.txt"),
                std::slice::from_ref(&rw_canon)
            )
            .is_err()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_mountinfo_target_unescapes_spaces() {
        let line = "42 29 0:30 / /tmp/newroot/my\\040dir rw,relatime - tmpfs tmpfs rw";
        assert_eq!(
            parse_mountinfo_target(line),
            Some(PathBuf::from("/tmp/newroot/my dir"))
        );
    }
}

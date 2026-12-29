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
use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use nix::sched::{CloneFlags, unshare};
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
    let _ = unbox_sys::set_pdeathsig(Signal::KILL.as_raw());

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
    for (idx, m) in spec.policy.mounts.iter().enumerate() {
        if m.mode == MountMode::Cow {
            let base = spec.paths.cow.join(format!("m{idx}"));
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

    match unbox_sys::fork_single_threaded().map_err(|err| {
        let _ = fs::remove_dir(&newroot);
        let _ = fs::remove_dir_all(&launch_cow_base);
        Error::Sandbox(format!("fork into PID namespace failed: {err}"))
    })? {
        ForkResult::Parent(child_pid) => {
            let status = unbox_sys::waitpid(child_pid)
                .map_err(|err| Error::Sandbox(format!("waitpid failed: {err}")))?;
            let _ = fs::remove_dir(&newroot);
            let _ = fs::remove_dir_all(&launch_cow_base);
            Ok(unbox_sys::decode_wait_status(status))
        }
        ForkResult::Child => {
            let _ = unbox_sys::set_pdeathsig(Signal::KILL.as_raw());
            match run_pid1_child(&spec, &newroot, &cow_dirs, &launch_cow_base, uid, gid) {
                Ok(never) => match never {},
                Err(err) => {
                    eprintln!("unbox sandbox setup error: {err}");
                    std::process::exit(126);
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
                    // Remount read-only (best-effort on /sys which has nested kernel mounts).
                    if name_str != "sys" {
                        let _ = remount_ro(&dst);
                    }
                }
            }
        }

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
        let x11_dir = sandbox_tmp.join(".X11-unix");
        fs::create_dir_all(&x11_dir).map_err(|source| Error::Io {
            path: x11_dir.clone(),
            source,
        })?;
        fs::set_permissions(&x11_dir, fs::Permissions::from_mode(0o1777)).ok();
        let x11_target = x11_dir.join(format!("X{display_num}"));
        File::create(&x11_target).map_err(|source| Error::Io {
            path: x11_target.clone(),
            source,
        })?;
        mount_bind(host_x11_sock, &x11_target)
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
        let wl_target = xdg_run.join("wayland-0");
        File::create(&wl_target).map_err(|source| Error::Io {
            path: wl_target.clone(),
            source,
        })?;
        mount_bind(&spec.paths.wayland_sock, &wl_target)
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
    let _ = remount_ro(&sandbox_in);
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
    let mut indexed: Vec<(usize, &MountSpec)> = spec.policy.mounts.iter().enumerate().collect();
    indexed.sort_by_key(|(_, m)| m.target.components().count());
    for (idx, m) in indexed {
        apply_user_mount(newroot, m, idx, &cow_dirs[idx], launch_cow_base)?;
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
    let _ = setrlimit(
        Resource::Core,
        Rlimit {
            current: Some(0),
            maximum: Some(0),
        },
    );
    if spec.policy.max_procs > 0 {
        let _ = setrlimit(
            Resource::Nproc,
            Rlimit {
                current: Some(spec.policy.max_procs),
                maximum: Some(spec.policy.max_procs),
            },
        );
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
        let dst = dev.join(node);
        if src.exists() {
            File::create(&dst).map_err(|source| Error::Io {
                path: dst.clone(),
                source,
            })?;
            mount_bind(&src, &dst)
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

fn apply_user_mount(
    newroot: &Path,
    spec: &MountSpec,
    mount_idx: usize,
    cow_pair: &(PathBuf, PathBuf),
    launch_cow_base: &Path,
) -> Result<()> {
    let source = fs::canonicalize(&spec.source).map_err(|source| Error::Io {
        path: spec.source.clone(),
        source,
    })?;
    let rel = spec
        .target
        .strip_prefix("/")
        .map_err(|_| Error::InvalidArgument("mount target must be absolute".into()))?;
    let dst = newroot.join(rel);

    let is_dir = source.is_dir();
    if is_dir {
        fs::create_dir_all(&dst).map_err(|source| Error::Io {
            path: dst.clone(),
            source,
        })?;
    } else {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|source| Error::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        File::create(&dst).map_err(|source| Error::Io {
            path: dst.clone(),
            source,
        })?;
    }

    match spec.mode {
        MountMode::Ro => {
            mount_bind(&source, &dst).map_err(|err| {
                Error::Sandbox(format!("ro bind {} failed: {err}", source.display()))
            })?;
            remount_ro(&dst)?;
        }
        MountMode::Cow => {
            if !is_dir {
                return Err(Error::InvalidArgument(format!(
                    "cow overlay mount requires a directory: {}",
                    source.display()
                )));
            }
            mount_cow_overlay(
                &source,
                &dst,
                cow_pair,
                &launch_cow_base.join(format!("m{mount_idx}")),
            )?;
        }
        MountMode::Rw => {
            mount_bind(&source, &dst).map_err(|err| {
                Error::Sandbox(format!("rw bind {} failed: {err}", source.display()))
            })?;
            if spec.guards && is_dir {
                for guard_rel in WRITE_GUARDS {
                    let g_src = source.join(guard_rel);
                    let Ok(g_canon) = fs::canonicalize(&g_src) else {
                        continue;
                    };
                    if !g_canon.starts_with(&source) {
                        continue;
                    }
                    let g_dst = dst.join(guard_rel);
                    if g_dst.exists() && mount_bind(&g_canon, &g_dst).is_ok() {
                        let _ = remount_ro(&g_dst);
                    }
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
    let src_opt = escape_overlay_opt(source);
    let shared_upper_opt = escape_overlay_opt(shared_upper);
    let shared_work_opt = escape_overlay_opt(shared_work);

    let primary_opts = format!(
        "lowerdir={src_opt},upperdir={shared_upper_opt},workdir={shared_work_opt},userxattr"
    );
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
    let launch_upper_opt = escape_overlay_opt(&launch_upper);
    let launch_work_opt = escape_overlay_opt(&launch_work);

    // First try stacking the session's shared upperdir read-only over the host
    // lowerdir so prior CoW edits in the session remain visible to concurrent
    // launches.
    let stacked_opts = format!(
        "lowerdir={shared_upper_opt}:{src_opt},upperdir={launch_upper_opt},workdir={launch_work_opt},userxattr"
    );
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
    let direct_opts = format!(
        "lowerdir={src_opt},upperdir={launch_upper_opt},workdir={launch_work_opt},userxattr"
    );
    try_mount_overlay(dst, &direct_opts)?.map_err(|err| {
        Error::Sandbox(format!(
            "cow overlay mount {} failed: {err}",
            source.display()
        ))
    })
}

fn try_mount_overlay(dst: &Path, opts: &str) -> Result<std::result::Result<(), rustix::io::Errno>> {
    let opts_c = CString::new(opts.as_bytes())
        .map_err(|_| Error::InvalidArgument("mount path contains NUL".into()))?;
    Ok(mount(
        "overlay",
        dst,
        "overlay",
        MountFlags::NOSUID | MountFlags::NODEV,
        Some(opts_c.as_c_str()),
    ))
}

fn escape_overlay_opt(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\\' | ',' | ':') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Remount a bind mount read-only while preserving locked kernel mount flags
/// (required inside unprivileged user namespaces).
pub(crate) fn remount_ro(path: &Path) -> Result<()> {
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
            escape_overlay_opt(Path::new("/tmp/a,b:c\\d")),
            "/tmp/a\\,b\\:c\\\\d"
        );
        assert_eq!(
            escape_overlay_opt(Path::new("/tmp/simple/path")),
            "/tmp/simple/path"
        );
    }
}

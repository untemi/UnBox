//! The only crate in UnBox that contains `unsafe`.
//!
//! These are minimal, audited wrappers around Linux syscalls that have no safe
//! wrapper in `rustix` or `nix`. Every other crate in the workspace enforces
//! `#![forbid(unsafe_code)]`.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::raw::{c_int, c_long, c_uint, c_ulong, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering, fence};

/// Result of [`fork_single_threaded`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkResult {
    /// Returned in the parent process with the child's PID.
    Parent(i32),
    /// Returned in the newly created child process.
    Child,
}

fn cvt(ret: c_long) -> io::Result<c_long> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// Invoke `pivot_root(2)` to swap the root filesystem.
pub fn pivot_root(new_root: &CStr, put_old: &CStr) -> io::Result<()> {
    // SAFETY: both arguments are valid NUL-terminated C strings that are only
    // read by the kernel during the syscall.
    let ret = unsafe { libc::syscall(libc::SYS_pivot_root, new_root.as_ptr(), put_old.as_ptr()) };
    cvt(ret).map(|_| ())
}

#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

const SYS_MOUNT_SETATTR: c_long = 442;
const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
const MOUNT_ATTR_NOSUID: u64 = 0x0000_0002;
const MOUNT_ATTR_NODEV: u64 = 0x0000_0004;
const AT_SYMLINK_NOFOLLOW_U: c_uint = 0x0100;
const AT_EMPTY_PATH_U: c_uint = 0x1000;
const AT_RECURSIVE_U: c_uint = 0x8000;

/// Set `MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV` on a mount
/// path via `mount_setattr(2)`, optionally recursing into all child mounts.
///
/// Unlike `mount(MS_REMOUNT | MS_BIND | MS_RDONLY)`, `mount_setattr` only adds
/// restrictive flags without clearing locked kernel mount flags, and supports
/// atomic recursive read-only remounts (`AT_RECURSIVE`).
pub fn mount_setattr_ro(path: &CStr, recursive: bool) -> io::Result<()> {
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV,
        attr_clr: 0,
        propagation: 0,
        userns_fd: 0,
    };
    let mut flags = AT_SYMLINK_NOFOLLOW_U;
    if recursive {
        flags |= AT_RECURSIVE_U;
    }
    // SAFETY: `path` is a valid NUL-terminated C string and `attr` matches the
    // Linux `struct mount_attr` v0 ABI (32 bytes) for the duration of the call.
    let ret = unsafe {
        libc::syscall(
            SYS_MOUNT_SETATTR,
            libc::AT_FDCWD,
            path.as_ptr(),
            flags,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    };
    cvt(ret).map(|_| ())
}

/// Set `MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV` on an open
/// file descriptor via `mount_setattr(2)` with `AT_EMPTY_PATH`.
pub fn mount_setattr_ro_fd(fd: c_int, recursive: bool) -> io::Result<()> {
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV,
        attr_clr: 0,
        propagation: 0,
        userns_fd: 0,
    };
    let mut flags = AT_EMPTY_PATH_U;
    if recursive {
        flags |= AT_RECURSIVE_U;
    }
    // SAFETY: empty C string literal and `attr` are valid for the syscall.
    let ret = unsafe {
        libc::syscall(
            SYS_MOUNT_SETATTR,
            fd,
            c"".as_ptr(),
            flags,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    };
    cvt(ret).map(|_| ())
}

/// Return the parent process ID (`getppid(2)`).
pub fn getppid() -> i32 {
    // SAFETY: `getppid` takes no arguments and always succeeds.
    unsafe { libc::getppid() }
}

/// Terminate the calling process immediately via `_exit(2)` without running
/// `atexit` handlers or flushing inherited stdio buffers.
pub fn exit_immediately(code: i32) -> ! {
    // SAFETY: `_exit` is async-signal-safe and never returns.
    unsafe { libc::_exit(code) }
}

/// Create a `O_CLOEXEC` pipe pair `(read_end, write_end)`.
pub fn pipe_cloexec() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as c_int; 2];
    // SAFETY: `fds` is a valid 2-element output buffer for `pipe2`.
    let ret = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe2` returned 0 and populated two newly owned file descriptors.
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

fn cstr_from_os(os: &std::ffi::OsStr) -> io::Result<CString> {
    CString::new(os.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path component contains NUL byte",
        )
    })
}

fn open_dir_fd_raw(dirfd: c_int, name: &CStr, nofollow: bool) -> io::Result<OwnedFd> {
    let mut flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    if nofollow {
        flags |= libc::O_NOFOLLOW;
    }
    // SAFETY: `name` is a valid NUL-terminated C string.
    let fd = unsafe { libc::openat(dirfd, name.as_ptr(), flags) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: `openat` succeeded and returned a newly owned fd.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

/// Walk `rel` strictly beneath `root`, creating missing directories without
/// following any symlinks (`O_NOFOLLOW`), and return an owned directory fd.
///
/// When `replace_final_symlink` is `true` and the final path component is a
/// symlink (or non-directory file), it is unlinked via `unlinkat` before
/// creating the directory.
pub fn ensure_dir_no_follow(
    root: &Path,
    rel: &Path,
    replace_final_symlink: bool,
) -> io::Result<OwnedFd> {
    let c_root = cstr_from_os(root.as_os_str())?;
    let mut cur = open_dir_fd_raw(libc::AT_FDCWD, &c_root, false)?;
    let mut comps = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(name) => comps.push(cstr_from_os(name)?),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "relative path contains disallowed component",
                ));
            }
        }
    }
    let last_idx = comps.len().saturating_sub(1);
    for (idx, comp) in comps.iter().enumerate() {
        // SAFETY: `cur` is a valid dirfd and `comp` is a valid NUL-terminated C string.
        let mk = unsafe { libc::mkdirat(cur.as_raw_fd(), comp.as_ptr(), 0o755) };
        if mk < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return Err(err);
            }
        }
        match open_dir_fd_raw(cur.as_raw_fd(), comp, true) {
            Ok(next) => cur = next,
            Err(err)
                if replace_final_symlink
                    && idx == last_idx
                    && matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) =>
            {
                // SAFETY: `cur` is a valid dirfd; `unlinkat(..., 0)` removes the
                // symlink/non-dir entry without following it.
                let unl = unsafe { libc::unlinkat(cur.as_raw_fd(), comp.as_ptr(), 0) };
                if unl < 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: `cur` is a valid dirfd and `comp` is a valid C string.
                let mk2 = unsafe { libc::mkdirat(cur.as_raw_fd(), comp.as_ptr(), 0o755) };
                if mk2 < 0 {
                    let err2 = io::Error::last_os_error();
                    if err2.raw_os_error() != Some(libc::EEXIST) {
                        return Err(err2);
                    }
                }
                cur = open_dir_fd_raw(cur.as_raw_fd(), comp, true)?;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(cur)
}

/// Walk `rel` strictly beneath `root` without following any symlinks, creating
/// parent directories and (if absent) a regular mountpoint file without
/// truncating any existing file, and return an owned `O_PATH` / read fd.
pub fn ensure_file_no_follow(root: &Path, rel: &Path) -> io::Result<OwnedFd> {
    let mut comps = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(name) => comps.push(cstr_from_os(name)?),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "relative path contains disallowed component",
                ));
            }
        }
    }
    let Some((file_name, parent_comps)) = comps.split_last() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file path cannot be empty",
        ));
    };
    let c_root = cstr_from_os(root.as_os_str())?;
    let mut cur = open_dir_fd_raw(libc::AT_FDCWD, &c_root, false)?;
    for comp in parent_comps {
        // SAFETY: `cur` is a valid dirfd and `comp` is a valid C string.
        let mk = unsafe { libc::mkdirat(cur.as_raw_fd(), comp.as_ptr(), 0o755) };
        if mk < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return Err(err);
            }
        }
        cur = open_dir_fd_raw(cur.as_raw_fd(), comp, true)?;
    }
    // Create the placeholder file without O_TRUNC and without following symlinks.
    // SAFETY: `cur` is a valid dirfd and `file_name` is a valid C string.
    let fd = unsafe {
        libc::openat(
            cur.as_raw_fd(),
            file_name.as_ptr(),
            libc::O_CREAT | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a newly owned file descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `owned` is a valid fd and `st` is a valid out-parameter.
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st as *mut libc::stat) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected file mountpoint, found directory",
        ));
    }
    Ok(owned)
}

/// Open an existing path `rel` strictly beneath `root` without following any
/// symlinks on any component, returning an `O_PATH | O_CLOEXEC` descriptor.
pub fn open_under_no_follow(root: &Path, rel: &Path) -> io::Result<OwnedFd> {
    let c_root = cstr_from_os(root.as_os_str())?;
    let mut cur = open_dir_fd_raw(libc::AT_FDCWD, &c_root, false)?;
    let mut comps = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(name) => comps.push(cstr_from_os(name)?),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "relative path contains disallowed component",
                ));
            }
        }
    }
    let last_idx = comps.len().saturating_sub(1);
    for (idx, comp) in comps.iter().enumerate() {
        let is_last = idx == last_idx;
        let flags = if is_last {
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        };
        // SAFETY: `cur` is a valid dirfd and `comp` is a valid C string.
        let fd = unsafe { libc::openat(cur.as_raw_fd(), comp.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `openat` returned a newly owned fd.
        let next = unsafe { OwnedFd::from_raw_fd(fd) };
        // On Linux, `O_PATH | O_NOFOLLOW` succeeds on a symlink (opening the
        // symlink itself instead of failing with `ELOOP`). Reject symlinks
        // explicitly via `fstat`.
        if is_last {
            // SAFETY: `libc::stat` is a plain C struct safe to zero-initialize.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: `next` is a valid `O_PATH` fd and `st` is a valid out-parameter.
            if unsafe { libc::fstat(next.as_raw_fd(), &mut st as *mut libc::stat) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
                return Err(io::Error::from_raw_os_error(libc::ELOOP));
            }
        }
        cur = next;
    }
    Ok(cur)
}

/// Open an existing absolute path walking every component from `/` with
/// `O_NOFOLLOW`, ensuring no symlink is traversed anywhere in `path`.
pub fn open_path_no_follow(path: &Path) -> io::Result<OwnedFd> {
    let rel = path.strip_prefix("/").map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "open_path_no_follow requires an absolute path",
        )
    })?;
    open_under_no_follow(Path::new("/"), rel)
}

/// Non-blocking Linux `signalfd(2)` receiver for `SIGTERM`.
///
/// Blocks `SIGTERM` on the calling thread via `pthread_sigmask` so the signal
/// can be polled alongside other file descriptors and drained cleanly without
/// asynchronous signal handlers.
pub struct SigtermFd {
    fd: OwnedFd,
}

impl SigtermFd {
    /// Block `SIGTERM` on the calling thread and create a non-blocking,
    /// close-on-exec `signalfd` for `SIGTERM`.
    pub fn new() -> io::Result<Self> {
        // SAFETY: `sigset_t` is a plain C bitmask initialized by `sigemptyset`/`sigaddset`.
        let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        // SAFETY: `mask` is a valid stack `sigset_t`.
        if unsafe { libc::sigemptyset(&mut mask as *mut libc::sigset_t) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `mask` is initialized and `SIGTERM` is a valid signal number.
        if unsafe { libc::sigaddset(&mut mask as *mut libc::sigset_t, libc::SIGTERM) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: blocks `SIGTERM` on the calling thread before creating `signalfd`.
        let rc = unsafe {
            libc::pthread_sigmask(
                libc::SIG_BLOCK,
                &mask as *const libc::sigset_t,
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        // SAFETY: `mask` is a valid `sigset_t`; `-1` allocates a fresh `signalfd`.
        let fd = unsafe {
            libc::signalfd(
                -1,
                &mask as *const libc::sigset_t,
                libc::SFD_NONBLOCK | libc::SFD_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `signalfd` succeeded and returned a newly owned fd.
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    /// Drain all pending `signalfd_siginfo` structs without blocking.
    ///
    /// Returns `true` if at least one `SIGTERM` event was received.
    pub fn drain(&self) -> bool {
        let mut got_sigterm = false;
        // SAFETY: `signalfd_siginfo` is a plain C struct safe to zero-initialize.
        let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::signalfd_siginfo>();
        loop {
            // SAFETY: `self.fd` is a valid `signalfd` and `info` has length `size`.
            let n = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    (&mut info as *mut libc::signalfd_siginfo).cast::<c_void>(),
                    size,
                )
            };
            if n == size as isize {
                if info.ssi_signo == libc::SIGTERM as u32 {
                    got_sigterm = true;
                }
            } else if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            } else {
                break;
            }
        }
        got_sigterm
    }
}

impl AsFd for SigtermFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl AsRawFd for SigtermFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// Set the parent-death signal (`PR_SET_PDEATHSIG`) for the calling thread.
pub fn set_pdeathsig(signal: i32) -> io::Result<()> {
    // SAFETY: `prctl(PR_SET_PDEATHSIG, sig, 0, 0, 0)` takes 4 `c_ulong` varargs.
    let ret = unsafe {
        libc::prctl(
            libc::PR_SET_PDEATHSIG,
            c_ulong::from(signal as u32),
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        )
    };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Enable `PR_SET_NO_NEW_PRIVS` on the calling process so `execve` can never
/// grant additional privileges (and unprivileged seccomp filters are allowed).
pub fn set_no_new_privs() -> io::Result<()> {
    // SAFETY: `prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)` takes 4 `c_ulong` varargs.
    let ret = unsafe {
        libc::prctl(
            libc::PR_SET_NO_NEW_PRIVS,
            1 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        )
    };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Load a raw cBPF seccomp filter onto the calling process.
///
/// Automatically sets `PR_SET_NO_NEW_PRIVS` first. The byte slice must consist
/// of little-endian 8-byte `sock_filter` instructions.
pub fn seccomp_load(filter_bytes: &[u8]) -> io::Result<()> {
    if filter_bytes.is_empty() || !filter_bytes.len().is_multiple_of(8) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "seccomp filter must be a non-empty multiple of 8 bytes",
        ));
    }
    let count = filter_bytes.len() / 8;
    let len = u16::try_from(count).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "seccomp filter exceeds u16 length",
        )
    })?;

    let mut insns = Vec::with_capacity(count);
    for chunk in filter_bytes.as_chunks::<8>().0 {
        insns.push(libc::sock_filter {
            code: u16::from_le_bytes([chunk[0], chunk[1]]),
            jt: chunk[2],
            jf: chunk[3],
            k: u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
        });
    }

    set_no_new_privs()?;

    let prog = libc::sock_fprog {
        len,
        filter: insns.as_mut_ptr(),
    };
    // SAFETY: `prog` points to `insns` which lives for the entire `prctl` call,
    // `PR_SET_NO_NEW_PRIVS` has just been enabled, and all 4 `c_ulong` varargs
    // expected by glibc/musl `prctl` are supplied explicitly.
    let ret = unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER as c_ulong,
            &prog as *const libc::sock_fprog,
            0 as c_ulong,
            0 as c_ulong,
        )
    };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: c_int,
}

#[repr(C)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
const PR_CAP_AMBIENT: c_int = 47;
const PR_CAP_AMBIENT_CLEAR_ALL: c_ulong = 4;

/// Drop all Linux capabilities (ambient, bounding, effective, permitted, inheritable).
pub fn drop_all_caps() -> io::Result<()> {
    // Clear ambient capabilities (ignore EINVAL on older kernels).
    // SAFETY: integer-only prctl call with explicit 4 `c_ulong` varargs.
    let _ = unsafe {
        libc::prctl(
            PR_CAP_AMBIENT,
            PR_CAP_AMBIENT_CLEAR_ALL,
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        )
    };

    // Drop every capability from the bounding set until EINVAL.
    for cap in 0..64u32 {
        // SAFETY: integer-only prctl call with explicit 4 `c_ulong` varargs.
        let ret = unsafe {
            libc::prctl(
                libc::PR_CAPBSET_DROP,
                c_ulong::from(cap),
                0 as c_ulong,
                0 as c_ulong,
                0 as c_ulong,
            )
        };
        if ret < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINVAL) {
                break;
            }
            return Err(err);
        }
    }

    // Clear effective, permitted, and inheritable sets via capset(2).
    let header = CapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let data = [
        CapData {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        },
        CapData {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        },
    ];
    // SAFETY: `header` and `data` match the kernel v3 capset ABI and live for
    // the duration of the syscall.
    let ret =
        unsafe { libc::syscall(libc::SYS_capset, &header as *const CapHeader, data.as_ptr()) };
    cvt(ret).map(|_| ())
}

/// Fork the current process after verifying it is single-threaded.
///
/// Checking `/proc/self/status` guarantees no sibling threads hold locks across
/// `fork(2)`, which is what makes the child safe to execute Rust code before
/// `execve`.
pub fn fork_single_threaded() -> io::Result<ForkResult> {
    let status = fs::read_to_string("/proc/self/status")?;
    let threads = status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0);
    if threads != 1 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("refusing to fork with {threads} active threads"),
        ));
    }
    // SAFETY: we verified `Threads: 1`, so no other thread can hold a lock or
    // mutate shared memory across fork.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        Err(io::Error::last_os_error())
    } else if pid == 0 {
        Ok(ForkResult::Child)
    } else {
        Ok(ForkResult::Parent(pid))
    }
}

/// Wait for a child process by PID and return its raw wait status.
pub fn waitpid(pid: i32) -> io::Result<c_int> {
    let mut status: c_int = 0;
    loop {
        // SAFETY: `status` is a valid stack out-parameter.
        let ret = unsafe { libc::waitpid(pid, &mut status as *mut c_int, 0) };
        if ret < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        return Ok(status);
    }
}

/// Decode a raw waitpid status into a shell-style exit code.
pub fn decode_wait_status(status: c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

/// Check whether `TIOCSTI` is a valid constant (for tests / seccomp parity).
pub const TIOCSTI_IOCTL: c_uint = 0x5412;

fn validate_shm_map_len(file: &fs::File, len: usize) -> io::Result<()> {
    if len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shm mapping length must be > 0",
        ));
    }
    if len > isize::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shm mapping length exceeds isize::MAX",
        ));
    }
    let file_len = file.metadata()?.len();
    if file_len < len as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("shm backing file too small ({file_len} < {len})"),
        ));
    }
    Ok(())
}

/// Read-write memory-mapped shared memory region (`MAP_SHARED`) for host-only
/// double-buffered compositor frame streaming.
///
/// Uses relaxed atomic loads/stores with acquire/release fences so concurrent
/// cross-process slot reads and writes are sound under Rust's memory model
/// while running at full memory bandwidth.
pub struct ShmWriter {
    ptr: NonNull<u8>,
    len: usize,
}

impl ShmWriter {
    /// Map `file` read-write for `len` bytes (`len` must be > 0, `<= isize::MAX`,
    /// and within the backing file size).
    pub fn map(file: &fs::File, len: usize) -> io::Result<Self> {
        validate_shm_map_len(file, len)?;
        // SAFETY: `file` is a valid open file descriptor verified to have at
        // least `len` bytes (`0 < len <= isize::MAX`); `mmap` returns either a
        // valid page-aligned pointer or `MAP_FAILED`.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null pointer"))?;
        Ok(Self { ptr, len })
    }

    /// Total mapped size in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the mapping length is zero.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Atomically write `src` into `[offset..offset + src.len()]` with a
    /// trailing `Release` fence so readers see all pixel bytes before the
    /// Unix-socket frame notification arrives.
    pub fn write_bytes(&self, offset: usize, src: &[u8]) -> bool {
        let Some(end) = offset.checked_add(src.len()) else {
            return false;
        };
        if end > self.len {
            return false;
        }
        let base = self.ptr.as_ptr();
        let mut i = 0usize;
        if offset.is_multiple_of(8) {
            let n8 = src.len() / 8;
            // SAFETY: `base + offset` is 8-byte aligned (`mmap` is page-aligned
            // and `offset % 8 == 0`) and `end <= self.len`.
            let dst64 = unsafe { base.add(offset).cast::<AtomicU64>() };
            for idx in 0..n8 {
                let s = idx * 8;
                let word = u64::from_ne_bytes([
                    src[s],
                    src[s + 1],
                    src[s + 2],
                    src[s + 3],
                    src[s + 4],
                    src[s + 5],
                    src[s + 6],
                    src[s + 7],
                ]);
                // SAFETY: `idx < n8` is within the mapped slice.
                unsafe { (*dst64.add(idx)).store(word, Ordering::Relaxed) };
            }
            i = n8 * 8;
        }
        // SAFETY: `offset + i..end` is within the mapped slice.
        let dst8 = unsafe { base.add(offset).cast::<AtomicU8>() };
        while i < src.len() {
            // SAFETY: `i < src.len()` is within the mapped slice.
            unsafe { (*dst8.add(i)).store(src[i], Ordering::Relaxed) };
            i += 1;
        }
        fence(Ordering::Release);
        true
    }
}

impl Drop for ShmWriter {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` came from a successful `mmap` call.
        unsafe {
            let _ = libc::munmap(self.ptr.as_ptr().cast::<c_void>(), self.len);
        }
    }
}

/// Read-only memory-mapped shared memory region (`MAP_SHARED`) for `unbox watch`.
pub struct ShmReader {
    ptr: NonNull<u8>,
    len: usize,
}

impl ShmReader {
    /// Map `file` read-only for `len` bytes (`len` must be > 0, `<= isize::MAX`,
    /// and within the backing file size).
    pub fn map(file: &fs::File, len: usize) -> io::Result<Self> {
        validate_shm_map_len(file, len)?;
        // SAFETY: `file` is a valid open file descriptor verified to have at
        // least `len` bytes (`0 < len <= isize::MAX`).
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null pointer"))?;
        Ok(Self { ptr, len })
    }

    /// Total mapped size in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the mapping length is zero.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Atomically copy `[offset..offset + byte_len]` into `dst` (reusing `dst`'s
    /// allocation) with a leading `Acquire` fence.
    pub fn read_into(&self, offset: usize, byte_len: usize, dst: &mut Vec<u8>) -> bool {
        let Some(end) = offset.checked_add(byte_len) else {
            return false;
        };
        if end > self.len {
            return false;
        }
        fence(Ordering::Acquire);
        dst.resize(byte_len, 0);
        let base = self.ptr.as_ptr();
        let mut i = 0usize;
        if offset.is_multiple_of(8) {
            let n8 = byte_len / 8;
            // SAFETY: `base + offset` is 8-byte aligned and `end <= self.len`.
            let src64 = unsafe { base.add(offset).cast::<AtomicU64>() };
            for idx in 0..n8 {
                // SAFETY: `idx < n8` is within the mapped slice.
                let word = unsafe { (*src64.add(idx)).load(Ordering::Relaxed) };
                let s = idx * 8;
                dst[s..s + 8].copy_from_slice(&word.to_ne_bytes());
            }
            i = n8 * 8;
        }
        // SAFETY: `offset + i..end` is within the mapped slice.
        let src8 = unsafe { base.add(offset).cast::<AtomicU8>() };
        while i < byte_len {
            // SAFETY: `i < byte_len` is within the mapped slice.
            dst[i] = unsafe { (*src8.add(i)).load(Ordering::Relaxed) };
            i += 1;
        }
        true
    }
}

impl Drop for ShmReader {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` came from a successful `mmap` call.
        unsafe {
            let _ = libc::munmap(self.ptr.as_ptr().cast::<c_void>(), self.len);
        }
    }
}

/// Headless hardware GLES renderer and optional DRM render node path.
#[cfg(feature = "gles")]
pub struct HeadlessGles {
    /// Hardware GLES renderer initialized via `EGL_EXT_platform_device`.
    pub renderer: smithay::backend::renderer::gles::GlesRenderer,
    /// Path to the DRM render node (e.g. `/dev/dri/renderD128`), if reported.
    pub render_node: Option<std::path::PathBuf>,
}

/// Initialize a headless hardware [`GlesRenderer`](smithay::backend::renderer::gles::GlesRenderer)
/// using `EGL_EXT_platform_device`.
///
/// Prefers the first non-software EGL device whose DRM render node can be opened
/// read/write by the current user, falling back to the first non-software EGL
/// device. Returns an error if no hardware EGL device is usable so callers can
/// fall back to Pixman software rendering.
#[cfg(feature = "gles")]
pub fn create_headless_gles_renderer() -> Result<HeadlessGles, String> {
    use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay};
    use smithay::backend::renderer::gles::GlesRenderer;

    let devices: Vec<EGLDevice> = EGLDevice::enumerate()
        .map_err(|e| format!("EGLDevice::enumerate failed: {e}"))?
        .filter(|d| !d.is_software())
        .collect();
    if devices.is_empty() {
        return Err("no hardware EGL devices available".into());
    }

    // Prefer a device with a render node the current user can open read+write.
    let mut ordered = Vec::with_capacity(devices.len());
    let mut rest = Vec::new();
    for dev in devices {
        let usable = dev.render_device_path().ok().is_some_and(|p| {
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(p)
                .is_ok()
        });
        if usable {
            ordered.push(dev);
        } else {
            rest.push(dev);
        }
    }
    ordered.extend(rest);

    let mut last_err = String::from("no usable hardware EGL device");
    for dev in ordered {
        let render_node = dev
            .render_device_path()
            .ok()
            .or_else(|| dev.drm_device_path().ok());
        // SAFETY: `dev` is a freshly enumerated valid `EGLDevice` handle from `libEGL`.
        let display = match unsafe { EGLDisplay::new(dev) } {
            Ok(d) => d,
            Err(e) => {
                last_err = format!("EGLDisplay::new failed: {e}");
                continue;
            }
        };
        let context = match EGLContext::new(&display) {
            Ok(c) => c,
            Err(e) => {
                last_err = format!("EGLContext::new failed: {e}");
                continue;
            }
        };
        // SAFETY: `context` is a valid surfaceless `EGLContext` owned exclusively by `GlesRenderer`.
        match unsafe { GlesRenderer::new(context) } {
            Ok(renderer) => {
                return Ok(HeadlessGles {
                    renderer,
                    render_node,
                });
            }
            Err(e) => {
                last_err = format!("GlesRenderer::new failed: {e}");
            }
        }
    }
    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seccomp_rejects_unaligned_or_empty_filter() {
        assert!(seccomp_load(&[]).is_err());
        assert!(seccomp_load(&[1, 2, 3]).is_err());
    }

    #[test]
    fn shm_writer_and_reader_roundtrip_atomically() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "unbox-sys-shm-test-{}-{nanos}.shm",
            std::process::id()
        ));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(8192).unwrap();

        let writer = ShmWriter::map(&file, 8192).unwrap();
        let reader = ShmReader::map(&file, 8192).unwrap();
        let payload: Vec<u8> = (0..1027u32).map(|i| (i % 251) as u8).collect();
        assert!(writer.write_bytes(4096, &payload));

        let mut out = Vec::new();
        assert!(reader.read_into(4096, payload.len(), &mut out));
        assert_eq!(out, payload);
        assert!(!reader.read_into(8000, 1024, &mut out));

        drop(reader);
        drop(writer);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn shm_map_rejects_undersized_file_and_oversized_len() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "unbox-sys-shm-small-{}-{nanos}.shm",
            std::process::id()
        ));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(64).unwrap();

        assert!(ShmWriter::map(&file, 4096).is_err());
        assert!(ShmReader::map(&file, 4096).is_err());
        assert!(ShmWriter::map(&file, (isize::MAX as usize) + 1).is_err());
        assert!(ShmReader::map(&file, (isize::MAX as usize) + 1).is_err());

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn no_follow_helpers_reject_symlinks_and_parent_traversal() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("unbox-sys-nofollow-{}-{nanos}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("unbox-sys-outside-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let sentinel = outside.join("keep.txt");
        fs::write(&sentinel, b"precious").unwrap();

        std::os::unix::fs::symlink(&outside, root.join("link_dir")).unwrap();
        std::os::unix::fs::symlink(&sentinel, root.join("link_file")).unwrap();

        // Traversal and symlink escape must fail without touching `outside`.
        assert!(ensure_dir_no_follow(&root, Path::new("../escape"), false).is_err());
        assert!(ensure_dir_no_follow(&root, Path::new("link_dir/sub"), false).is_err());
        assert!(ensure_file_no_follow(&root, Path::new("link_dir/keep.txt")).is_err());
        assert!(ensure_file_no_follow(&root, Path::new("link_file")).is_err());
        assert!(open_under_no_follow(&root, Path::new("link_file")).is_err());
        assert_eq!(fs::read(&sentinel).unwrap(), b"precious");

        // replace_final_symlink replaces the symlink itself with a real directory
        // without touching the symlink's target.
        let replaced = ensure_dir_no_follow(&root, Path::new("link_dir"), true).unwrap();
        drop(replaced);
        assert!(
            fs::symlink_metadata(root.join("link_dir"))
                .unwrap()
                .is_dir()
        );
        assert!(outside.is_dir());
        assert_eq!(fs::read(&sentinel).unwrap(), b"precious");

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }
}

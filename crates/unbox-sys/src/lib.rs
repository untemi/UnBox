//! The only crate in UnBox that contains `unsafe`.
//!
//! These are thin wrappers around Linux syscalls that have no safe wrapper in
//! `rustix` or `nix`. Every function has one job, validates its arguments, and
//! returns an owned descriptor or an error. No pointer arithmetic or lifetime
//! tricks live here.
//!
//! The surface is deliberately small:
//!
//! - `open_tree` (syscall 428)
//! - `move_mount` (syscall 429)
//! - `ns_get_userns` (`NS_GET_USERNS` ioctl)
//!
//! `setns` and `unshare` use the safe `nix` wrappers in `unbox-platform`.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::raw::{c_int, c_long, c_ulong};

const AT_FDCWD: c_int = -100;
const AT_RECURSIVE: u32 = 0x8000;
const OPEN_TREE_CLONE: u32 = 1;
const OPEN_TREE_CLOEXEC: u32 = 0o2_000_000;
const MOVE_MOUNT_F_EMPTY_PATH: u32 = 0x0000_0004;
const NS_GET_USERNS: c_ulong = 0xb701;

#[cfg(target_arch = "x86_64")]
const SYS_OPEN_TREE: c_long = 428;
#[cfg(target_arch = "x86_64")]
const SYS_MOVE_MOUNT: c_long = 429;
#[cfg(target_arch = "aarch64")]
const SYS_OPEN_TREE: c_long = 428;
#[cfg(target_arch = "aarch64")]
const SYS_MOVE_MOUNT: c_long = 429;

fn cvt(ret: c_long) -> io::Result<c_long> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// Clone the mount tree at `path` into a detached mount descriptor.
///
/// The clone includes nested mounts. The caller needs `CAP_SYS_ADMIN` in the
/// current user namespace; UnBox only calls this after joining the sandbox
/// user namespace, where it has that capability.
pub fn open_tree(path: &CStr) -> io::Result<OwnedFd> {
    if path.to_bytes().is_empty() || path.to_bytes().contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "open_tree path must be a non-empty C string",
        ));
    }
    let flags = OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC | AT_RECURSIVE;
    // SAFETY: `path` is a valid NUL-terminated C string, and the syscall only
    // reads it. A non-negative return value is a new file descriptor owned by
    // this process, which is wrapped immediately.
    let ret =
        unsafe { libc::syscall(SYS_OPEN_TREE, AT_FDCWD, path.as_ptr(), c_ulong::from(flags)) };
    let fd = cvt(ret)?;
    // SAFETY: the kernel just returned this descriptor and no other owner
    // exists.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as c_int) })
}

/// Attach the detached mount `from` at `target`.
///
/// `MOVE_MOUNT_F_EMPTY_PATH` is always used, so `from` must be a mount
/// descriptor such as the one returned by [`open_tree`].
pub fn move_mount(from: BorrowedFd<'_>, target: &CStr) -> io::Result<()> {
    if target.to_bytes().is_empty() || target.to_bytes().contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "move_mount target must be a non-empty C string",
        ));
    }
    // SAFETY: the source is a live borrowed descriptor, the empty source path
    // is correct because `MOVE_MOUNT_F_EMPTY_PATH` is set, and `target` is a
    // valid NUL-terminated C string. No memory is retained after the call.
    let ret = unsafe {
        libc::syscall(
            SYS_MOVE_MOUNT,
            c_int::from(from.as_raw_fd()),
            c"".as_ptr(),
            AT_FDCWD,
            target.as_ptr(),
            c_ulong::from(MOVE_MOUNT_F_EMPTY_PATH),
        )
    };
    cvt(ret).map(|_| ())
}

/// Return the user namespace that owns the namespace referred to by `ns`.
///
/// This is `NS_GET_USERNS`. The returned descriptor can be passed to
/// `setns(2)` to gain the capabilities that namespace grants, which is how a
/// live grant is composed without a broker.
pub fn ns_get_userns(ns: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    // SAFETY: `ioctl` receives a live descriptor and a request that takes no
    // argument and returns a new descriptor. A non-negative return value is an
    // owned descriptor, wrapped immediately.
    let ret = unsafe { libc::ioctl(ns.as_raw_fd(), NS_GET_USERNS) };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the ioctl returned a fresh descriptor with no other owner.
    Ok(unsafe { OwnedFd::from_raw_fd(ret) })
}

#[cfg(test)]
mod tests {
    use super::ns_get_userns;
    use std::ffi::CString;
    use std::fs::File;
    use std::os::fd::{AsFd, AsRawFd};

    #[test]
    fn user_namespace_of_the_mount_namespace_is_a_user_namespace() {
        let mnt = File::open("/proc/self/ns/mnt").expect("mount namespace");
        let user = ns_get_userns(mnt.as_fd()).expect("NS_GET_USERNS");
        let link = std::fs::read_link(format!("/proc/self/fd/{}", user.as_raw_fd()))
            .expect("namespace link");
        assert!(
            link.to_string_lossy().starts_with("user:["),
            "unexpected namespace link: {}",
            link.display()
        );
    }

    #[test]
    fn open_tree_rejects_an_empty_path() {
        let path = CString::new("").expect("cstring");
        assert!(super::open_tree(&path).is_err());
    }
}

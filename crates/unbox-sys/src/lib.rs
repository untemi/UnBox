//! The only crate in UnBox that contains `unsafe`.
//!
//! These are minimal, audited wrappers around Linux syscalls that have no safe
//! wrapper in `rustix` or `nix`. Every other crate in the workspace enforces
//! `#![forbid(unsafe_code)]`.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

use std::ffi::CStr;
use std::fs;
use std::io;
use std::os::raw::{c_int, c_long, c_uint, c_ulong};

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

/// Set the parent-death signal (`PR_SET_PDEATHSIG`) for the calling thread.
pub fn set_pdeathsig(signal: i32) -> io::Result<()> {
    // SAFETY: `prctl(PR_SET_PDEATHSIG, sig, 0, 0, 0)` takes only integer args.
    let ret = unsafe {
        libc::prctl(
            libc::PR_SET_PDEATHSIG,
            c_ulong::from(signal as u32),
            0,
            0,
            0,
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
    // SAFETY: `prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)` takes only constant args.
    let ret = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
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
    // and `PR_SET_NO_NEW_PRIVS` has just been enabled.
    let ret = unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &prog as *const libc::sock_fprog,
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
    // SAFETY: integer-only prctl call.
    let _ = unsafe { libc::prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0) };

    // Drop every capability from the bounding set until EINVAL.
    for cap in 0..64u32 {
        // SAFETY: integer-only prctl call.
        let ret = unsafe { libc::prctl(libc::PR_CAPBSET_DROP, c_ulong::from(cap), 0, 0, 0) };
        if ret < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINVAL) {
                break;
            }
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
}

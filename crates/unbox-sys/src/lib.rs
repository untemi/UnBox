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
use std::os::fd::AsRawFd;
use std::os::raw::{c_int, c_long, c_uint, c_ulong, c_void};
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
    /// Map `file` read-write for `len` bytes (`len` must be > 0 and within file size).
    pub fn map(file: &fs::File, len: usize) -> io::Result<Self> {
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shm mapping length must be > 0",
            ));
        }
        // SAFETY: `file` is a valid open file descriptor sized to at least `len`
        // bytes by the caller; `mmap` returns either a valid page-aligned pointer
        // or `MAP_FAILED`.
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
    /// Map `file` read-only for `len` bytes.
    pub fn map(file: &fs::File, len: usize) -> io::Result<Self> {
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shm mapping length must be > 0",
            ));
        }
        // SAFETY: `file` is a valid open file descriptor of at least `len` bytes.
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
}

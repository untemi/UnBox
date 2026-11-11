//! Host GPU availability probing.
//!
//! GPU passthrough is best-effort. A session uses the host DRM device when a
//! usable render or card node is present and the current user can open it.
//! Otherwise the session starts with the CPU renderer.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::FileTypeExt;
use std::path::Path;

pub fn available() -> bool {
    available_at(Path::new("/dev/dri"))
}

fn available_at(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("renderD") || name.starts_with("card")) {
            return false;
        }
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        if !file_type.is_char_device() {
            return false;
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(entry.path())
            .is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::available_at;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "unbox-gpu-{label}-{}-{nanos:x}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn missing_directory_is_not_a_gpu() {
        assert!(!available_at(
            PathBuf::from("/definitely/not/a/gpu").as_path()
        ));
    }

    #[test]
    fn regular_files_are_not_a_gpu() {
        let path = temp_dir("regular");
        fs::write(path.join("renderD128"), b"not a device").unwrap();
        assert!(!available_at(&path));
        fs::remove_dir_all(path).unwrap();
    }
}

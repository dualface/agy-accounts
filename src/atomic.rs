//! Cross-platform atomic file replacement.

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Replace `path` atomically. The temp file gets a unique name in the same
/// directory, so concurrent writers never share it and a failed write leaves
/// any existing target untouched.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.agy-accounts.{}.{seq}", std::process::id()));
    let result = write_and_replace(&tmp, path, bytes);
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn write_and_replace(tmp: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mode = fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0o600);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, path)
}

#[cfg(windows)]
fn write_and_replace(tmp: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    // Close the handle before replacing so Windows permits moving the file.
    drop(f);

    let src = crate::win_sec::to_wide_null(tmp.as_os_str());
    let dst = crate::win_sec::to_wide_null(path.as_os_str());
    let ok = unsafe {
        MoveFileExW(
            src.as_ptr(),
            dst.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agy-atomic-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_and_replaces_file_atomically() {
        let dir = temp_dir("replace");
        let target = dir.join("settings.json");

        write_atomic(&target, b"{\"v\":1}\n").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"{\"v\":1}\n");

        write_atomic(&target, b"{\"v\":2}\n").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"{\"v\":2}\n");

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".agy-accounts."))
            .collect();
        assert!(leftovers.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleans_up_temp_file_on_io_failure() {
        let dir = temp_dir("fail");
        let target_dir = dir.join("existing-dir");
        fs::create_dir(&target_dir).unwrap();
        let sentinel = target_dir.join("keep.txt");
        fs::write(&sentinel, b"intact").unwrap();

        let err = write_atomic(&target_dir, b"new-content").unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read(&sentinel).unwrap(), b"intact");

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".agy-accounts."))
            .collect();
        assert!(leftovers.is_empty(), "temp file leaked: {leftovers:?}");

        let _ = fs::remove_dir_all(&dir);
    }
}

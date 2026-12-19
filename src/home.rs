//! Login directory check shared by the launcher and the mount helper.
#[cfg(target_os = "linux")]
use std::ffi::{CStr, OsStr};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use anyhow::{Result, ensure};

#[cfg(target_os = "macos")]
pub fn validate(home: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    // No elevated helper on macOS. Keep the caller's HOME exactly as supplied.
    let meta = std::fs::symlink_metadata(home)?;
    ensure!(
        home.is_absolute() && meta.is_dir() && meta.uid() == rustix::process::getuid().as_raw(),
        "HOME must be an owned directory"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn validate(home: &Path) -> Result<()> {
    // Called at startup, before either binary starts any threads.
    let pw = unsafe { libc::getpwuid(rustix::process::getuid().as_raw()) };
    ensure!(!pw.is_null(), "cannot resolve user");
    let login = unsafe { CStr::from_ptr((*pw).pw_dir) };
    ensure!(
        home.as_os_str() == OsStr::from_bytes(login.to_bytes()),
        "HOME must match login directory"
    );
    Ok(())
}

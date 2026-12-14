//! Login directory check shared by the launcher and the mount helper.
use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use anyhow::{Result, ensure};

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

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

#[cfg(windows)]
pub fn validate(home: &Path) -> Result<()> {
    ensure!(home.is_absolute(), "USERPROFILE must be an absolute path");
    let Some(id) = crate::win_sec::file_identity(home)? else {
        anyhow::bail!("USERPROFILE directory does not exist: {}", home.display());
    };
    ensure!(
        !id.is_reparse_point
            && id.is_dir
            && crate::win_sec::is_trusted_home_owner(&id.owner_sid)?,
        "USERPROFILE must be an owned non-reparse directory: {}",
        home.display()
    );
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    fn windows_validate_accepts_userprofile_and_rejects_relative_or_junction() {
        let profile = std::env::var_os("USERPROFILE").expect("USERPROFILE set");
        validate(Path::new(&profile)).unwrap();

        assert!(validate(Path::new("relative\\home")).is_err());

        let base = std::env::temp_dir().join(format!("agy-home-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let real = base.join("real");
        fs::create_dir_all(&real).unwrap();
        validate(&real).unwrap();

        let file = base.join("file.txt");
        fs::write(&file, b"x").unwrap();
        assert!(validate(&file).is_err());

        let junc = base.join("junc");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junc)
            .arg(&real)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(validate(&junc).is_err());

        let _ = fs::remove_dir(&junc);
        let _ = fs::remove_dir_all(&base);
    }
}

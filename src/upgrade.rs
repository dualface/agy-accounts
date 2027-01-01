//! Executable discovery and compatibility checks shared by Unix daemons,
//! plus cross-platform stable executable path resolution.

use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use anyhow::{Context, Result, bail};

#[cfg(unix)]
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(unix)]
pub(crate) type Ident = (u64, u64, u64, i64, i64, u32);

#[cfg(unix)]
pub(crate) fn ident(path: &Path) -> Option<Ident> {
    let m = fs::metadata(path).ok()?;
    Some((
        m.dev(),
        m.ino(),
        m.size(),
        m.mtime(),
        m.mtime_nsec(),
        m.mode(),
    ))
}

/// Path that keeps naming the installed binary across upgrades.
///
/// Homebrew installs each version under `<prefix>/Cellar/<formula>/<version>`
/// and deletes the old directory after an upgrade, so the resolved path of the
/// running binary goes stale. `<prefix>/opt/<formula>` is the symlink Homebrew
/// repoints at the linked version. Any other path is returned unchanged.
pub fn stable_exe_path(exe: &Path) -> PathBuf {
    #[cfg(unix)]
    if let Some(opt) = homebrew_opt(exe) {
        return opt;
    }
    exe.to_path_buf()
}

/// Match `<prefix>/Cellar/<formula>/<version>/bin/<file>` and describe the
/// `<prefix>/opt/<formula>` symlink that Homebrew replaces when it links a
/// new version.
#[cfg(unix)]
pub(crate) fn homebrew_opt(exe: &Path) -> Option<PathBuf> {
    let file = exe.file_name()?;
    let bin = exe.parent()?;
    let keg = bin.parent()?;
    let formula_dir = keg.parent()?;
    let cellar = formula_dir.parent()?;
    let prefix = cellar.parent()?;
    let formula = formula_dir.file_name()?;
    if bin.file_name()? != "bin" || cellar.file_name()? != "Cellar" || keg.file_name().is_none() {
        return None;
    }
    Some(prefix.join("opt").join(formula).join("bin").join(file))
}

#[cfg(unix)]
pub(crate) fn probe_version(exe: &Path) -> Result<u32> {
    let mut child = Command::new(exe)
        .args(["daemon", "--handover-version"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("run new binary")?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                bail!("new binary failed the version probe: {status}");
            }
            break;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("new binary did not answer the version probe");
        }
        thread::sleep(Duration::from_millis(20));
    }
    let mut out = String::new();
    // Don't wait on descendants that inherited the probe's stdout.
    let stdout = child.stdout.take().unwrap();
    rustix::fs::fcntl_setfl(&stdout, rustix::fs::OFlags::NONBLOCK)?;
    stdout.take(64).read_to_string(&mut out)?;
    if out.len() == 64 {
        bail!("invalid version probe response");
    }
    out.trim()
        .parse()
        .context("new binary does not support handover")
}

/// Homebrew can briefly unlink opt while changing kegs. Retry only a
/// missing executable, before a child has started. Otherwise a transient
/// installation gap becomes a failed quota record and excludes the account.
#[cfg(target_os = "macos")]
pub(crate) fn spawn_poll(command: &mut Command) -> std::io::Result<std::process::Child> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match command.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn stable_exe_path_maps_homebrew_cellar_to_opt() {
        for prefix in ["/home/linuxbrew/.linuxbrew", "/opt/homebrew"] {
            let exe = PathBuf::from(format!(
                "{prefix}/Cellar/agy-accounts/0.2.0/bin/agy-accounts"
            ));
            assert_eq!(
                stable_exe_path(&exe),
                PathBuf::from(format!("{prefix}/opt/agy-accounts/bin/agy-accounts"))
            );
        }
    }

    #[test]
    fn stable_exe_path_leaves_non_cellar_paths_unchanged() {
        for raw in [
            "/home/u/.local/bin/agy-accounts",
            "/opt/homebrew/opt/agy-accounts/bin/agy-accounts",
            "/opt/homebrew/Cellar/agy-accounts/0.2.0/libexec/agy-mount",
        ] {
            let exe = PathBuf::from(raw);
            assert_eq!(stable_exe_path(&exe), exe);
        }
    }
}

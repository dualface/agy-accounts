//! Account directory preparation and migration from the earlier
//! symlink-based layout (`<account>/antigravity-cli`, `<account>/base`).

use rustix::fs::{self as sys, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};

use crate::log;
use crate::paths::Paths;
use crate::shared::shared_kind;

/// Per-account state copied from the shared dir on first use, so a new
/// account starts with the host's migrations and onboarding state.
const SEED_FILES: [&str; 2] = ["jetski_state.pbtxt", "jetbox_summaries_proto.pb"];

fn open_dir(path: &Path) -> rustix::io::Result<OwnedFd> {
    sys::openat2(
        sys::CWD,
        path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
}

fn check_owner(dir: &OwnedFd, path: &Path) -> Result<()> {
    ensure!(
        sys::fstat(dir)?.st_uid == rustix::process::getuid().as_raw(),
        "unexpected directory owner: {}",
        path.display()
    );
    Ok(())
}

// Check existing paths before registration or migration can modify anything.
// The daemon may still need to detach a disconnected FUSE mount.
pub fn preflight(paths: &Paths, n: u32) -> Result<()> {
    let ap = paths.account(n);
    for path in [
        &paths.home,
        &paths.root,
        &ap.dir,
        &ap.store,
        &ap.cfg,
        &ap.mnt,
        &ap.gemini,
        &ap.gemini_mnt,
        &paths.real_gemini,
        &paths.real,
        &paths.real_cfg,
        &ap.dir.join("antigravity-cli"),
        &ap.dir.join("base"),
        &paths.root.join("shared"),
    ] {
        let is_fuse_mnt = path == &ap.mnt || path == &ap.gemini_mnt;
        match open_dir(path) {
            Ok(fd) => {
                if is_fuse_mnt && matches!(sys::fstat(&fd), Err(Errno::NOTCONN)) {
                    continue;
                }
                check_owner(&fd, path)?;
            }
            Err(Errno::NOENT) => (),
            Err(Errno::NOTCONN) if is_fuse_mnt => (),
            Err(e) => return Err(e).with_context(|| format!("check {}", path.display())),
        }
    }
    Ok(())
}

// Resolve each component without following links. Keep the same handle for
// permission changes, even if a concurrent rename replaces the original path.
fn ensure_dir(path: &Path, private: bool) -> Result<OwnedFd> {
    let dir = match open_dir(path) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => {
            let parent = ensure_dir(path.parent().context("missing parent")?, false)?;
            let name = path.file_name().context("missing directory name")?;
            match sys::mkdirat(&parent, name, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => (),
                Err(e) => return Err(e.into()),
            }
            sys::openat(
                &parent,
                name,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )?
        }
        Err(e) => return Err(e.into()),
    };
    check_owner(&dir, path)?;
    if private {
        let handle = sys::openat(
            &dir,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        sys::fchmod(handle, Mode::RWXU)?;
    }
    Ok(dir)
}

pub fn private_root(paths: &Paths) -> Result<OwnedFd> {
    ensure_dir(&paths.root, true)
}

fn pinned(fd: &OwnedFd) -> std::path::PathBuf {
    format!("/proc/self/fd/{}", fd.as_raw_fd()).into()
}

pub fn prepare(paths: &Paths, n: u32, mut clear_stale: impl FnMut(&Path)) -> Result<()> {
    preflight(paths, n)?;
    let ap = paths.account(n);
    clear_stale(&ap.mnt);
    clear_stale(&ap.gemini_mnt);
    let root = private_root(paths)?;
    let account = ensure_dir(&ap.dir, true)?;
    let store = ensure_dir(&ap.store, true)?;
    ensure_dir(&ap.cfg, true)?;
    ensure_dir(&ap.mnt, false)?;
    let gemini = ensure_dir(&ap.gemini, true)?;
    ensure_dir(&ap.gemini_mnt, false)?;
    ensure_dir(&paths.real_gemini, false)?;
    let real = ensure_dir(&paths.real, false)?;
    ensure_dir(&paths.real_cfg, false)?;

    let store_path = pinned(&store);
    let real_path = pinned(&real);
    migrate_legacy(
        &pinned(&root),
        &pinned(&account),
        &store_path,
        &real_path,
        n,
    )?;

    // Accounts that already logged in via unified OAuth need the per-account
    // session marker so agy keeps reading their unified token once ~/.gemini
    // is isolated from the host.
    let unified_token = store_path.join(crate::usage::UNIFIED_TOKEN_FILE);
    let unified_marker = pinned(&gemini).join(crate::usage::UNIFIED_SESSION_FILE);
    if unified_token.symlink_metadata().is_ok_and(|m| m.is_file()) && !unified_marker.try_exists()?
    {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&unified_marker)
            .with_context(|| format!("seed {}", crate::usage::UNIFIED_SESSION_FILE))?;
    }

    for f in SEED_FILES {
        let dst = store_path.join(f);
        let src = real_path.join(f);
        if !dst.try_exists()? && src.symlink_metadata().is_ok_and(|m| m.is_file()) {
            let mut input = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(src)?;
            let mut output = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&dst)?;
            if let Err(e) = io::copy(&mut input, &mut output) {
                let _ = fs::remove_file(&dst);
                return Err(e).with_context(|| format!("seed {f}"));
            }
        }
    }
    Ok(())
}

fn migrate_legacy(root: &Path, account: &Path, store: &Path, real: &Path, n: u32) -> Result<()> {
    let old = account.join("antigravity-cli");
    if old.try_exists()? {
        let legacy = sys::openat(
            sys::CWD,
            &old,
            OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        check_owner(&legacy, &old)?;
        for e in fs::read_dir(pinned(&legacy))?.flatten() {
            let name = e.file_name();
            let p = e.path();
            let t = e.file_type()?;
            if t.is_symlink() {
                fs::remove_file(&p)?;
            } else if t.is_dir() {
                if fs::remove_dir(&p).is_err() {
                    let target = real.join(&name);
                    if !target.exists() {
                        fs::rename(&p, &target)?;
                        log!(
                            "account {n}: moved legacy dir {} to shared",
                            name.to_string_lossy()
                        );
                    }
                }
            } else if name.to_str().and_then(shared_kind).is_some() {
                let dst = store.join(format!("{}.legacy", name.to_string_lossy()));
                fs::rename(&p, &dst)?;
                log!(
                    "account {n}: kept legacy {} as {}",
                    name.to_string_lossy(),
                    dst.display()
                );
            } else {
                let dst = store.join(&name);
                if !dst.exists() {
                    fs::rename(&p, &dst)?;
                }
            }
        }
        match fs::remove_dir(&old) {
            Ok(()) => log!("account {n}: migrated legacy layout"),
            Err(e) => log!("account {n}: legacy dir {} not empty: {e}", old.display()),
        }
    }
    let base = account.join("base");
    if base.is_dir() {
        fs::remove_dir_all(&base)?;
    }
    let view = root.join("shared");
    if view.is_dir() {
        match fs::remove_dir(&view) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn validates_before_chmod_or_migration() {
        let home = std::env::temp_dir().join(format!("agy-prepare-{}", std::process::id()));
        fs::create_dir(&home).unwrap();
        let paths = Paths {
            root: home.join(".agy-accounts"),
            runtime: home.join("run"),
            real_gemini: home.join(".gemini"),
            real: home.join(".gemini/antigravity-cli"),
            real_cfg: home.join(".config/antigravity"),
            home: home.clone(),
        };
        let ap = paths.account(1);
        let legacy = ap.dir.join("antigravity-cli");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("token"), "example").unwrap();
        let target = home.join("other");
        fs::create_dir(&target).unwrap();
        for path in [&target, &paths.root] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o750)).unwrap();
        }
        symlink(&target, &ap.cfg).unwrap();
        assert!(prepare(&paths, 1, |_| panic!("cleanup before checks")).is_err());
        assert!(ensure_dir(&ap.cfg, true).is_err());
        for path in [&target, &paths.root] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o750
            );
        }
        assert!(!ap.store.exists());
        assert!(legacy.join("token").exists());
        fs::remove_file(&ap.cfg).unwrap();
        symlink(&target, home.join(".config")).unwrap();
        assert!(prepare(&paths, 1, |_| unreachable!()).is_err());
        assert!(!target.join("antigravity").exists());
        fs::remove_file(home.join(".config")).unwrap();

        fs::create_dir_all(&paths.real).unwrap();
        fs::write(paths.real.join(SEED_FILES[0]), "seed").unwrap();
        prepare(&paths, 1, |_| ()).unwrap();
        assert_eq!(fs::read(ap.store.join("token")).unwrap(), b"example");
        assert_eq!(fs::read(ap.store.join(SEED_FILES[0])).unwrap(), b"seed");
        assert_eq!(
            fs::metadata(&ap.cfg).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&ap.gemini).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(!ap.gemini.join(crate::usage::UNIFIED_SESSION_FILE).exists());

        // An account with a unified OAuth token gets its per-account session marker.
        let ap2 = paths.account(2);
        fs::create_dir_all(&ap2.store).unwrap();
        fs::write(ap2.store.join(crate::usage::UNIFIED_TOKEN_FILE), "tok").unwrap();
        prepare(&paths, 2, |_| ()).unwrap();
        assert!(ap2.gemini.join(crate::usage::UNIFIED_SESSION_FILE).is_file());

        fs::remove_dir_all(home).unwrap();
    }
}

use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
    pub real_gemini: PathBuf,
    pub real: PathBuf,
    #[cfg(target_os = "linux")]
    pub real_cfg: PathBuf,
    pub root: PathBuf,
    pub runtime: PathBuf,
}

#[derive(Debug, Clone)]
pub struct AccountPaths {
    pub dir: PathBuf,
    pub store: PathBuf,
    #[cfg(target_os = "linux")]
    pub cfg: PathBuf,
    pub mnt: PathBuf,
    pub gemini: PathBuf,
    #[cfg(target_os = "linux")]
    pub gemini_mnt: PathBuf,
}

#[cfg(target_os = "macos")]
pub fn check_file(path: &std::path::Path) -> Result<bool> {
    use std::{fs, io, os::unix::fs::MetadataExt};
    match fs::symlink_metadata(path) {
        Ok(m) => {
            anyhow::ensure!(
                m.is_file() && m.nlink() == 1 && m.uid() == rustix::process::getuid().as_raw(),
                "expected an owned regular file: {}",
                path.display()
            );
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(windows)]
pub fn check_file(path: &std::path::Path) -> Result<bool> {
    let Some(id) = crate::win_sec::file_identity(path)? else {
        return Ok(false);
    };
    anyhow::ensure!(
        !id.is_reparse_point
            && !id.is_dir
            && id.nlink == 1
            && crate::win_sec::is_trusted_private_owner(&id.owner_sid)?,
        "expected an owned regular file: {}",
        path.display()
    );
    Ok(true)
}

impl Paths {
    pub fn from_env() -> Result<Self> {
        #[cfg(unix)]
        let home = PathBuf::from(env::var_os("HOME").context("HOME is not set")?);
        #[cfg(windows)]
        let home = PathBuf::from(env::var_os("USERPROFILE").context("USERPROFILE is not set")?);
        Self::from_home(home)
    }

    pub fn from_home(home: PathBuf) -> Result<Self> {
        if !home.is_absolute() {
            #[cfg(unix)]
            bail!("HOME must be an absolute path");
            #[cfg(windows)]
            bail!("USERPROFILE must be an absolute path");
        }
        let root = home.join(".agy-accounts");
        // Without a per-user runtime dir, stay inside the private account
        // root rather than a predictable /tmp path another user could squat.
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let runtime = root.join("run");
        #[cfg(target_os = "linux")]
        let runtime = match env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(base) => PathBuf::from(base).join("agy-accounts").join(format!(
                "{:08x}",
                fnv1a(root.as_os_str().as_encoded_bytes())
            )),
            None => root.join("run"),
        };
        Ok(Self {
            real_gemini: home.join(".gemini"),
            real: home.join(".gemini").join("antigravity-cli"),
            #[cfg(target_os = "linux")]
            real_cfg: home.join(".config").join("antigravity"),
            root,
            runtime,
            home,
        })
    }

    pub fn account(&self, n: u32) -> AccountPaths {
        let dir = self.root.join(n.to_string());
        AccountPaths {
            #[cfg(target_os = "linux")]
            store: dir.join("store"),
            #[cfg(target_os = "linux")]
            cfg: dir.join("config-antigravity"),
            #[cfg(target_os = "linux")]
            mnt: dir.join("mnt"),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            store: dir.join("gemini").join("antigravity-cli"),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            mnt: dir.join("gemini"),
            gemini: dir.join("gemini"),
            #[cfg(target_os = "linux")]
            gemini_mnt: dir.join("gemini-mnt"),
            dir,
        }
    }

    pub fn socket(&self) -> PathBuf {
        self.runtime.join("daemon.sock")
    }

    #[cfg(windows)]
    pub fn pipe_file(&self) -> PathBuf {
        self.runtime.join("daemon.pipe")
    }

    #[cfg(windows)]
    pub fn pipe_name(&self) -> Result<String> {
        let sid = crate::win_sec::current_user_sid_string()?;
        let normalized_root = normalize_win_path(&self.root);
        let sid_hash = fnv1a_64(sid.as_bytes());
        let root_hash = fnv1a_64(normalized_root.as_bytes());
        Ok(format!(
            r"\\.\pipe\agy-accounts-{sid_hash:016x}-{root_hash:016x}"
        ))
    }

    pub fn lock(&self) -> PathBuf {
        self.runtime.join("daemon.lock")
    }

    pub fn log(&self) -> PathBuf {
        self.root.join("daemon.log")
    }

    pub fn config(&self) -> PathBuf {
        self.root.join("config.json")
    }
}

#[cfg(target_os = "linux")]
fn fnv1a(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c9dc5;
    for b in bytes {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x01000193);
    }
    h
}

#[cfg(windows)]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x00000100000001b3);
    }
    h
}

#[cfg(windows)]
fn normalize_win_path(path: &std::path::Path) -> String {
    let s = path.to_string_lossy().replace('/', "\\");
    let trimmed = s.trim_end_matches('\\');
    trimmed.to_ascii_lowercase()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_account_layout_uses_gemini_dir() {
        let base = std::env::temp_dir().join("agy-paths-layout");
        let paths = Paths::from_home(base.clone()).unwrap();
        let ap = paths.account(2);
        assert_eq!(ap.gemini, base.join(".agy-accounts").join("2").join("gemini"));
        assert_eq!(ap.mnt, ap.gemini);
        assert_eq!(ap.store, ap.gemini.join("antigravity-cli"));
        assert_eq!(paths.runtime, base.join(".agy-accounts").join("run"));
        assert!(Paths::from_home(PathBuf::from("relative\\user")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_pipe_name_normalizes_separators_and_case() {
        let a = Paths {
            real_gemini: PathBuf::from(r"C:\Users\Test\.gemini"),
            real: PathBuf::from(r"C:\Users\Test\.gemini\antigravity-cli"),
            root: PathBuf::from(r"C:\Users\Test\.agy-accounts\"),
            runtime: PathBuf::from(r"C:\Users\Test\.agy-accounts\run"),
            home: PathBuf::from(r"C:\Users\Test"),
        };
        let b = Paths {
            real_gemini: PathBuf::from(r"c:/users/test/.gemini"),
            real: PathBuf::from(r"c:/users/test/.gemini/antigravity-cli"),
            root: PathBuf::from(r"c:/users/test/.agy-accounts"),
            runtime: PathBuf::from(r"c:/users/test/.agy-accounts/run"),
            home: PathBuf::from(r"c:/users/test"),
        };
        assert_eq!(a.pipe_name().unwrap(), b.pipe_name().unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn windows_check_file_rejects_dir_hardlink_and_reparse_point() {
        use std::fs;
        use std::process::Command;

        let dir = std::env::temp_dir().join(format!("agy-check-file-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Missing file -> Ok(false)
        assert!(!check_file(&dir.join("missing")).unwrap());

        // Regular single-link file -> Ok(true)
        let reg = dir.join("token");
        fs::write(&reg, b"ok").unwrap();
        assert!(check_file(&reg).unwrap());

        // Directory -> Err
        let sub = dir.join("subdir");
        fs::create_dir(&sub).unwrap();
        assert!(check_file(&sub).is_err());

        // Multi-hardlink file -> Err
        let hl = dir.join("token-link");
        fs::hard_link(&reg, &hl).unwrap();
        assert!(check_file(&reg).is_err());
        assert!(check_file(&hl).is_err());
        fs::remove_file(&hl).unwrap();
        assert!(check_file(&reg).unwrap());

        // Junction (reparse point) -> Err
        let junc = dir.join("junc");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junc)
            .arg(&sub)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(check_file(&junc).is_err());

        let _ = fs::remove_dir(&junc);
        let _ = fs::remove_dir_all(&dir);
    }
}
